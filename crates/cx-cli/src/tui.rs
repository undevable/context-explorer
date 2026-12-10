use crate::bridge::send_control_rpc;
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen,
};
use cx_core::metrics::MetricsSnapshot;
use serde_json::Value;
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant};

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = execute!(stdout, Show, LeaveAlternateScreen);
        let _ = disable_raw_mode();
    }
}

#[derive(Debug, Clone)]
struct DaemonStatusView {
    online: bool,
    daemon_version: String,
    sessions: u64,
    worktrees: u64,
    lsp_servers: u64,
    metrics: MetricsSnapshot,
    error_note: Option<String>,
}

impl DaemonStatusView {
    fn offline(err: String) -> Self {
        Self {
            online: false,
            daemon_version: "-".to_string(),
            sessions: 0,
            worktrees: 0,
            lsp_servers: 0,
            metrics: MetricsSnapshot::default(),
            error_note: Some(err),
        }
    }

    fn from_value(v: Value) -> Self {
        let metrics: MetricsSnapshot =
            serde_json::from_value(v["metrics"].clone()).unwrap_or_default();
        Self {
            online: true,
            daemon_version: v["daemon_version"].as_str().unwrap_or("?").to_string(),
            sessions: v["sessions"].as_u64().unwrap_or(0),
            worktrees: v["worktrees"].as_u64().unwrap_or(0),
            lsp_servers: v["lsp_servers"].as_u64().unwrap_or(0),
            metrics,
            error_note: None,
        }
    }
}

pub async fn run_top(socket_path: &Path, interval_ms: u64, once: bool) -> anyhow::Result<()> {
    if once {
        let view = fetch_status(socket_path).await;
        let frame = render_dashboard(&view, interval_ms, true);
        print!("{frame}");
        io::stdout().flush()?;
        return Ok(());
    }

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, Hide)?;
    let _guard = TerminalGuard;

    let poll_interval = Duration::from_millis(interval_ms);
    let mut last_fetch = Instant::now() - poll_interval;

    loop {
        if last_fetch.elapsed() >= poll_interval {
            let current = fetch_status(socket_path).await;
            last_fetch = Instant::now();
            let frame = render_dashboard(&current, interval_ms, false);
            execute!(stdout, MoveTo(0, 0), Clear(ClearType::All))?;
            write!(stdout, "{}", frame.replace('\n', "\r\n"))?;
            stdout.flush()?;
        }

        // Poll keyboard events every 100ms for responsive q / Esc / Ctrl+C exit.
        if event::poll(Duration::from_millis(100))? {
            if let Event::Key(key) = event::read()? {
                let quit = matches!(
                    key.code,
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q')
                ) || (key.code == KeyCode::Char('c')
                    && key.modifiers.contains(KeyModifiers::CONTROL));
                if quit {
                    break;
                }
            }
        }
    }

    Ok(())
}

async fn fetch_status(socket_path: &Path) -> DaemonStatusView {
    match send_control_rpc(socket_path, "cx/status").await {
        Ok(val) => DaemonStatusView::from_value(val),
        Err(e) => DaemonStatusView::offline(e.to_string()),
    }
}

/// Smooth 24-bit RGB gradient from red (0.0) -> amber (0.5) -> green (1.0).
fn score_rgb(score: f64) -> (u8, u8, u8) {
    let s = score.clamp(0.0, 1.0);
    if s < 0.5 {
        let t = s * 2.0;
        let r = lerp(239.0, 245.0, t);
        let g = lerp(68.0, 158.0, t);
        let b = lerp(68.0, 11.0, t);
        (r, g, b)
    } else {
        let t = (s - 0.5) * 2.0;
        let r = lerp(245.0, 34.0, t);
        let g = lerp(158.0, 197.0, t);
        let b = lerp(11.0, 94.0, t);
        (r, g, b)
    }
}

fn lerp(a: f64, b: f64, t: f64) -> u8 {
    (a + (b - a) * t).round().clamp(0.0, 255.0) as u8
}

fn fg_rgb(r: u8, g: u8, b: u8, text: &str) -> String {
    format!("\x1b[38;2;{r};{g};{b}m{text}\x1b[0m")
}

fn bold(text: &str) -> String {
    format!("\x1b[1m{text}\x1b[0m")
}

fn dim(text: &str) -> String {
    format!("\x1b[2m{text}\x1b[0m")
}

fn color_bar(score: f64, width: usize) -> String {
    let s = score.clamp(0.0, 1.0);
    let filled = (s * width as f64).round() as usize;
    let empty = width.saturating_sub(filled);
    let (r, g, b) = score_rgb(s);
    let bar = format!("{}{}", "█".repeat(filled), "░".repeat(empty));
    fg_rgb(r, g, b, &bar)
}

fn percentile(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) as f64 * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn render_dashboard(view: &DaemonStatusView, interval_ms: u64, once: bool) -> String {
    let m = &view.metrics;
    let reqs = m.explore_requests;
    let non_degraded = reqs.saturating_sub(m.explore_degraded);
    let full_mode_rate = if reqs > 0 {
        non_degraded as f64 / reqs as f64
    } else {
        1.0
    };

    let avg_conf = if m.max_p_full_samples > 0 {
        m.max_p_full_sum / m.max_p_full_samples as f64
    } else {
        0.0
    };
    let conf_score = (avg_conf / 0.55).clamp(0.0, 1.0);

    let savings_ratio = if m.total_baseline_tokens > 0 {
        1.0 - (m.total_returned_tokens as f64 / m.total_baseline_tokens as f64)
    } else {
        0.0
    };
    let savings_score = (savings_ratio / 0.60).clamp(0.0, 1.0);

    let cache_rate = if reqs > 0 {
        m.cache_hits as f64 / reqs as f64
    } else {
        0.0
    };

    let low_conf_rate = if reqs > 0 {
        m.low_confidence_count as f64 / reqs as f64
    } else {
        0.0
    };

    let mut lats = m.explore_latency_ms_samples.clone();
    lats.sort_unstable();
    let p50 = percentile(&lats, 0.50);
    let p95 = percentile(&lats, 0.95);
    let avg_lat = if !lats.is_empty() {
        lats.iter().sum::<u64>() / lats.len() as u64
    } else {
        0
    };
    let lat_score = if reqs == 0 {
        1.0
    } else {
        (1.0 - (p50 as f64 / 15_000.0)).clamp(0.0, 1.0)
    };

    let health = if reqs == 0 {
        if view.online {
            1.0
        } else {
            0.0
        }
    } else {
        (0.35 * full_mode_rate
            + 0.30 * conf_score
            + 0.25 * savings_score
            + 0.10 * (1.0 - low_conf_rate))
            .clamp(0.0, 1.0)
    };

    let mut out = String::new();
    let status_badge = if view.online {
        fg_rgb(34, 197, 94, "● ONLINE")
    } else {
        fg_rgb(239, 68, 68, "● OFFLINE")
    };
    let hint = if once {
        "snapshot (--once)"
    } else {
        "poll: 1s | press q or Esc to quit"
    };
    out.push_str(&format!(
        "{}  {}  {}  {}\n",
        bold("cx top - Context Explorer Live Monitor"),
        status_badge,
        dim(&format!("v{}", view.daemon_version)),
        dim(hint)
    ));
    if let Some(err) = &view.error_note {
        out.push_str(&format!(
            "{}\n",
            fg_rgb(239, 68, 68, &format!("Daemon unreachable: {err}"))
        ));
    }
    out.push_str(&format!(
        "Sessions: {}  |  Worktrees: {}  |  LSP Servers: {}  |  Explore: {}  |  Resolve: {}\n",
        view.sessions, view.worktrees, view.lsp_servers, reqs, m.resolve_requests
    ));
    out.push_str(&dim(&"─".repeat(84)));
    out.push('\n');

    let (hr, hg, hb) = score_rgb(health);
    out.push_str(&format!(
        "{:<22} {} {:>5.1}%  {}\n",
        bold("Overall Quality Score"),
        color_bar(health, 20),
        health * 100.0,
        fg_rgb(hr, hg, hb, quality_label(health))
    ));

    let (fr, fg, fb) = score_rgb(full_mode_rate);
    out.push_str(&format!(
        "{:<22} {} {:>5.1}%  {}\n",
        "Full-Mode Rate",
        color_bar(full_mode_rate, 20),
        full_mode_rate * 100.0,
        fg_rgb(fr, fg, fb, &format!("{non_degraded}/{reqs} non-degraded"))
    ));

    let (cr, cg, cb) = score_rgb(conf_score);
    out.push_str(&format!(
        "{:<22} {} {:>5.3}   {}\n",
        "Avg Confidence (p_full)",
        color_bar(conf_score, 20),
        avg_conf,
        fg_rgb(cr, cg, cb, &format!("low-conf: {}", m.low_confidence_count))
    ));

    let (sr, sg, sb) = score_rgb(savings_score);
    out.push_str(&format!(
        "{:<22} {} {:>5.1}%  {}\n",
        "Token Savings vs File",
        color_bar(savings_score, 20),
        savings_ratio * 100.0,
        fg_rgb(
            sr,
            sg,
            sb,
            &format!(
                "{} / {} tok (full:{} skel:{})",
                m.total_returned_tokens,
                m.total_baseline_tokens,
                m.total_full_blocks,
                m.total_skeleton_blocks
            )
        )
    ));

    let (lr, lg, lb) = score_rgb(lat_score);
    out.push_str(&format!(
        "{:<22} {} {:>4}ms  {}\n",
        "Latency P50",
        color_bar(lat_score, 20),
        p50,
        fg_rgb(
            lr,
            lg,
            lb,
            &format!(
                "avg={}ms  p95={}ms  cache_hit={:.1}%",
                avg_lat,
                p95,
                cache_rate * 100.0
            )
        )
    ));

    out.push_str(&dim(&"─".repeat(84)));
    out.push('\n');
    out.push_str(&bold("Recent explore_codebase calls:\n"));
    if m.recent_explores.is_empty() {
        out.push_str(&dim("  (no explore_codebase requests recorded yet)\n"));
    } else {
        out.push_str(&dim(&format!(
            "  {:<16} {:<26} {:>7} {:>7} {:>6} {:>7} {}\n",
            "WORKSPACE", "INTENT", "LATENCY", "SAVINGS", "CONF", "BLOCKS", "MODE"
        )));
        for ev in m.recent_explores.iter().rev().take(8) {
            let sav = if ev.baseline_tokens > 0 {
                1.0 - (ev.returned_tokens as f64 / ev.baseline_tokens as f64)
            } else {
                0.0
            };
            let sav_score = (sav / 0.60).clamp(0.0, 1.0);
            let (svr, svg, svb) = score_rgb(sav_score);
            let sav_str = fg_rgb(svr, svg, svb, &format!("{:>5.1}%", sav * 100.0));

            let ev_conf = (ev.max_p_full as f64 / 0.55).clamp(0.0, 1.0);
            let (cvr, cvg, cvb) = score_rgb(ev_conf);
            let conf_str = fg_rgb(cvr, cvg, cvb, &format!("{:>5.2}", ev.max_p_full));

            let mode_str = if ev.cache_hit {
                fg_rgb(34, 197, 94, "CACHE")
            } else if let Some(ref dr) = ev.degraded_reason {
                fg_rgb(239, 68, 68, dr)
            } else {
                fg_rgb(34, 197, 94, "FULL")
            };

            let ws_short = truncate(&ev.workspace, 16);
            let intent_short = truncate(&ev.intent, 26);
            let blocks_str = format!("{}/{}", ev.full_blocks, ev.full_blocks + ev.skeleton_blocks);
            out.push_str(&format!(
                "  {:<16} {:<26} {:>5}ms {} {} {:>7} {}\n",
                ws_short, intent_short, ev.latency_ms, sav_str, conf_str, blocks_str, mode_str
            ));
        }
    }

    let _ = interval_ms;
    out
}

fn quality_label(score: f64) -> &'static str {
    if score >= 0.75 {
        "EXCELLENT"
    } else if score >= 0.50 {
        "GOOD"
    } else if score >= 0.25 {
        "FAIR"
    } else {
        "POOR"
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let prefix: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{prefix}…")
    }
}
