//! 手动运行的环回 HTTP 实验，复现命令见 docs/validation/2026-11-29-r2-streaming.md。
#[path = "r2_streaming_bench/candidate.rs"]
mod candidate;
#[path = "r2_streaming_bench/fixture.rs"]
mod fixture;
#[path = "r2_streaming_bench/lab.rs"]
mod lab;

use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use lab::{Lab, Link, Observation};
use reqwest::Client;
use serde_json::Value;
use tower::ServiceExt;

const MIB: usize = 1024 * 1024;
const PATH: &str = "/v1beta/models/demo:generateContent";
const BALANCED: Link = Link {
    down_mib: 16,
    up_mib: 12,
    rtt_ms: 25,
};
const FAST_SOURCE: Link = Link {
    down_mib: 96,
    up_mib: 12,
    rtt_ms: 80,
};
const UNTIMED: Link = Link {
    down_mib: 256,
    up_mib: 256,
    rtt_ms: 1,
};

#[derive(Clone, Copy)]
enum Mode {
    Current,
    Single,
    After5,
    After8,
    After5Parallel,
}

impl Mode {
    fn label(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Single => "single",
            Self::After5 => "after5",
            Self::After8 => "after8",
            Self::After5Parallel => "after5-parallel",
        }
    }

    fn threshold(self) -> Option<usize> {
        match self {
            Self::After5 | Self::After5Parallel => Some(5 * MIB),
            Self::After8 => Some(8 * MIB),
            Self::Single | Self::Current => None,
        }
    }

    fn concurrency(self) -> usize {
        if matches!(self, Self::After5Parallel) {
            2
        } else {
            1
        }
    }
}

fn response(raw: &[u8]) -> Bytes {
    let b64 = STANDARD.encode(raw);
    [candidate::PREFIX, b64.as_bytes(), candidate::SUFFIX]
        .concat()
        .into()
}

fn current_router(lab: &Lab, dir: &std::path::Path) -> Router {
    let mut config = rust_sync_proxy::test_config();
    config.upstream_base_url = lab.base.clone();
    config.image_host_mode = "r2".into();
    config.r2_endpoint = lab.base.clone();
    config.r2_bucket = "bucket".into();
    config.r2_access_key_id = "bench".into();
    config.r2_secret_access_key = "bench".into();
    config.r2_public_base_url = format!("{}/bucket", lab.base);
    config.proxy_r2_output_urls = false;
    config.inline_data_url_cache_dir = dir.join("cache").display().to_string();
    config.blob_spill_dir = dir.join("blobs").display().to_string();
    rust_sync_proxy::build_router(config)
}

async fn run_current(router: &Router, base: &str) -> Result<()> {
    let request = Request::post(PATH)
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"contents":[{"parts":[{"text":"bench"}]}],"output":"url"}"#,
        ))?;
    let res = router.clone().oneshot(request).await?;
    ensure!(res.status().is_success(), "proxy status {}", res.status());
    let response: Value = serde_json::from_slice(&to_bytes(res.into_body(), 4096).await?)?;
    let url = response
        .pointer("/candidates/0/content/parts/0/inlineData/data")
        .and_then(Value::as_str)
        .context("proxy response lacks URL")?;
    ensure!(
        url.starts_with(&format!("{base}/bucket/images/")),
        "proxy did not return the R2 URL"
    );
    Ok(())
}

async fn run_candidate(client: &Client, lab: &Lab, mode: Mode) -> Result<()> {
    candidate::run(
        client,
        &format!("{}{PATH}", lab.base),
        &format!("{}/bucket/probe", lab.base),
        mode.threshold(),
        mode.concurrency(),
    )
    .await
}

fn check_success(obs: &Observation, size: usize, mode: Mode) -> Result<()> {
    ensure!(
        obs.upstream_requests == 1 && obs.committed && obs.aborts == 0,
        "{obs:?}"
    );
    if mode.threshold().is_some_and(|limit| size > limit) {
        ensure!(
            (obs.creates, obs.puts, obs.completes) == (1, 0, 1)
                && obs.parts.len() == size.div_ceil(candidate::PART_BYTES)
                && obs.parts.iter().sum::<usize>() == size
                && (1..=mode.concurrency()).contains(&obs.peak_active_parts),
            "{obs:?}"
        );
    } else {
        ensure!(
            (obs.creates, obs.puts, obs.completes) == (0, 1, 0) && obs.parts.is_empty(),
            "{obs:?}"
        );
        ensure!(
            obs.first_data.context("no uploaded bytes")?
                >= obs.source_last.context("no upstream EOF")?,
            "{obs:?}"
        );
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Sample {
    transfer: f64,
    wall: f64,
    lead: f64,
    peak_parts: usize,
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

async fn trial(
    mode: Mode,
    size: usize,
    lab: &Lab,
    router: &Router,
    client: &Client,
) -> Result<Sample> {
    lab.reset();
    let started = Instant::now();
    match mode {
        Mode::Current => run_current(router, &lab.base).await?,
        _ => run_candidate(client, lab, mode).await?,
    }
    let wall = ms(started.elapsed());
    let obs = lab.observation();
    check_success(&obs, size, mode)?;
    let start = obs.source_start.context("no upstream request")?;
    let eof = obs.source_last.context("no last upstream chunk")?;
    let data = obs.first_data.context("no upload data")?;
    let ready = obs.object_ready.context("no acknowledged object")?;
    Ok(Sample {
        transfer: ms(ready - start),
        wall,
        lead: ms(eof - start) - ms(data - start),
        peak_parts: obs.peak_active_parts,
    })
}

fn stats(values: impl Iterator<Item = f64>) -> (f64, f64, f64) {
    let mut sorted: Vec<_> = values.collect();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    let median = (sorted[mid] + sorted[(sorted.len() - 1) / 2]) / 2.0;
    (median, sorted[0], sorted[sorted.len() - 1])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "local timed comparison"]
async fn compare_response_uploads() -> Result<()> {
    let rounds: usize = std::env::var("R2_BENCH_ROUNDS")
        .unwrap_or_else(|_| "5".into())
        .parse()?;
    ensure!(rounds > 0, "R2_BENCH_ROUNDS must be positive");
    let filter = std::env::var("R2_BENCH_CASE").ok();
    let cases = [
        ("balanced-4", 4 * MIB, BALANCED),
        ("balanced-5.25", 5 * MIB + MIB / 4, BALANCED),
        ("balanced-12", 12 * MIB, BALANCED),
        ("fast-source-12", 12 * MIB, FAST_SOURCE),
    ];
    ensure!(
        filter
            .as_ref()
            .is_none_or(|pick| cases.iter().any(|(name, _, _)| name == pick)),
        "unknown R2_BENCH_CASE"
    );
    let modes = [
        Mode::Current,
        Mode::Single,
        Mode::After5,
        Mode::After8,
        Mode::After5Parallel,
    ];
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(30))
        .build()?;
    for (case, size, link) in cases {
        if filter.as_ref().is_some_and(|name| name != case) {
            continue;
        }
        let raw = fixture::png(size);
        let lab = Lab::new(link, response(&raw), raw).await?;
        let dir = tempfile::tempdir()?;
        let router = current_router(&lab, dir.path());
        let mut samples = modes.map(|_| Vec::new());
        for round in 0..=rounds {
            for j in 0..modes.len() {
                // 第零轮预热，随后轮换首个方案。
                let i = (round + j) % modes.len();
                let mode = modes[i];
                let s = trial(mode, size, &lab, &router, &client)
                    .await
                    .with_context(|| format!("{case}/{} round {round}", mode.label()))?;
                if round > 0 {
                    println!(
                        "sample,{case},{},{round},{:.1},{:.1},{:.1},{}",
                        mode.label(),
                        s.transfer,
                        s.wall,
                        s.lead,
                        s.peak_parts
                    );
                    samples[i].push(s);
                }
            }
        }
        for (mode, rows) in modes.into_iter().zip(samples) {
            let (median, lo, hi) = stats(rows.iter().map(|s| s.transfer));
            let (wall, _, _) = stats(rows.iter().map(|s| s.wall));
            let (lead, _, _) = stats(rows.iter().map(|s| s.lead));
            println!(
                "summary,{case},{},{rounds},{median:.1},{lo:.1},{hi:.1},{wall:.1},{lead:.1}",
                mode.label()
            );
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "local protocol and fault checks"]
async fn boundaries_and_aborts() -> Result<()> {
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()?;
    for size in [5 * MIB - 1, 5 * MIB, 5 * MIB + 1, 10 * MIB] {
        let raw = fixture::png(size);
        let lab = Lab::new(UNTIMED, response(&raw), raw).await?;
        run_candidate(&client, &lab, Mode::After5Parallel).await?;
        check_success(&lab.observation(), size, Mode::After5Parallel)?;
    }
    for fault in [
        "bad-small",
        "bad-base64-tail",
        "truncated-json",
        "truncated-http",
        "part-1-failed",
        "part-2-failed",
    ] {
        let small = fault == "bad-small";
        let raw = fixture::png(if small { MIB } else { 9 * MIB });
        let mut wire = response(&raw).to_vec();
        match fault {
            "bad-small" | "bad-base64-tail" => {
                let last = wire.len() - candidate::SUFFIX.len() - 1;
                wire[last] = b'!';
            }
            "truncated-json" => {
                wire.pop();
            }
            _ => {}
        }
        let lab = Lab::new(UNTIMED, wire.into(), raw).await?;
        match fault {
            "truncated-http" => lab.truncate_http_body(),
            "part-1-failed" => lab.fail_part(1),
            "part-2-failed" => lab.fail_part(2),
            _ => {}
        }
        ensure!(
            run_candidate(&client, &lab, Mode::After5Parallel)
                .await
                .is_err(),
            "{fault} unexpectedly succeeded"
        );
        let obs = lab.observation();
        ensure!(
            obs.upstream_requests == 1 && !obs.committed && obs.puts == 0 && obs.completes == 0,
            "{fault}: {obs:?}"
        );
        let sessions = usize::from(!small);
        ensure!(
            (obs.creates, obs.aborts) == (sessions, sessions),
            "{fault}: {obs:?}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "check the current OpenAI URL and error contracts"]
async fn openai_single_image_contract() -> Result<()> {
    for (size, bad_tail) in [(4 * MIB, false), (12 * MIB, false), (12 * MIB, true)] {
        let raw = fixture::png(size);
        let mut encoded = STANDARD.encode(&raw);
        if bad_tail {
            encoded.pop();
            encoded.push('!');
        }
        let wire = serde_json::to_vec(&serde_json::json!({"data": [{"b64_json": encoded}]}))?;
        let lab = Lab::new(UNTIMED, wire.into(), raw).await?;
        let dir = tempfile::tempdir()?;
        let req = Request::post("/v1/images/generations")
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"model":"gpt-image-2","prompt":"bench","response_format":"url"}"#,
            ))?;
        let res = current_router(&lab, dir.path()).oneshot(req).await?;
        let status = res.status();
        let body: Value = serde_json::from_slice(&to_bytes(res.into_body(), 4096).await?)?;
        let obs = lab.observation();
        if bad_tail {
            ensure!(
                status == 502 && body["error"]["kind"] == "invalid_base64",
                "{status} {body}"
            );
            ensure!(
                obs.upstream_requests == 1 && obs.puts == 0 && obs.creates == 0 && !obs.committed,
                "{obs:?}"
            );
        } else {
            ensure!(status.is_success(), "{status} {body}");
            let url = body["data"][0]["url"].as_str().context("no image URL")?;
            ensure!(url.starts_with(&format!("{}/bucket/images/", lab.base)));
            check_success(&obs, size, Mode::Current)?;
        }
    }
    Ok(())
}
