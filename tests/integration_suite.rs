use std::fs::{self, OpenOptions};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use chrono::{NaiveDate, Utc};
use notify::event::{ModifyKind, RenameMode};
use notify::{Event, EventKind};
use serde_json::{json, Value};
use tempfile::TempDir;
use tiny_http::{Header, Response, Server, StatusCode};

use pressrun::algolia::strip_hn_html;
use pressrun::audit::{build_skeptic_audit_report, normalize_audit_subject};
use pressrun::briefing::{
    atomic_write_if_changed, ensure_buckets_pinned, ingest_briefing_checkboxes_only,
    load_morning_carryover, reconcile_briefing_file, reconcile_saved_bookmarks_file,
    render_briefing_full, render_briefing_markdown, render_briefing_with_carryover, SelfWriteGuard,
    WriteOutcome,
};
use pressrun::client::ZeliClient;
use pressrun::config::{AppConfig, DEFAULT_LAUNCHD_LABEL};
use pressrun::daemon::{
    enable_fd_append_mode, fold_briefing_events, is_relevant_briefing_event,
    probe_active_daemon_pid, rotate_logs_if_needed, DaemonLock, SyncScheduler,
};
use pressrun::db::{is_story_mature, HydrationState, Store};
use pressrun::launchd::{render_launchd_plist, LaunchdSpec};
use pressrun::mcp::{read_next_rpc_frame, serve_mcp_stdio};
use pressrun::parser::{
    extract_markdown_links, parse_daily_papers_json, parse_digest_md, parse_hn_content_json,
    parse_story_md, DigestEntry,
};

fn fixture_str(name: &str) -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("failed reading fixture {}: {e}", p.display()))
}

fn test_config(tmp: &TempDir, base_url: &str) -> AppConfig {
    AppConfig {
        base_url: base_url.to_string(),
        algolia_base_url: base_url.to_string(),
        algolia_fallback: false,
        include_papers_in_briefing: true,
        user_agent: "pressrun-test/1.2.2 (+local-suite)".to_string(),
        data_dir: tmp.path().join("data"),
        briefings_dir: tmp.path().join("briefings"),
        mcp_hydration_timeout_ms: 2_000,
        sync_timeout_ms: 5_000,
        mature_hours: 36,
        backfill_delay_ms: 0,
        morning_min_stories: 15,
        max_log_bytes: 5 * 1024 * 1024,
        ..AppConfig::default()
    }
}

#[test]
fn parses_all_four_real_wire_edge_cases() {
    let en = parse_digest_md(&fixture_str("digest_en_2026-11-26.md")).expect("parse EN digest");
    let zh = parse_digest_md(&fixture_str("digest_zh_2026-11-26.md")).expect("parse ZH digest");
    assert_eq!(en.date.as_deref(), Some("2026-11-26"));
    assert_eq!(zh.language.as_deref(), Some("zh"));
    assert!(!en.entries.is_empty() && !zh.entries.is_empty());

    let self_post = zh
        .entries
        .iter()
        .find(|e| e.id == 50655664)
        .expect("self-post 50655664");
    assert!(self_post.orig_url.is_none());

    let intel_font = zh
        .entries
        .iter()
        .find(|e| e.id == 50653667)
        .expect("Intel One Mono story");
    assert_eq!(
        intel_font.orig_domain.as_deref(),
        Some("github.com/intel/intel-one-mono")
    );

    let ext = parse_story_md(&fixture_str("story_external_50646108.md")).expect("parse external");
    assert_eq!(ext.id, 50646108);
    assert!(ext
        .original_title
        .as_deref()
        .unwrap_or("")
        .contains("[Algorithmic Complexity Lower Bounds]"));
    assert_eq!(
        ext.orig_url.as_deref(),
        Some("https://scottaaronson.blog/?p=10379")
    );
    assert!(ext.key_quote.is_some());
    assert!(ext.comments.len() >= 5);

    let ask = parse_story_md(&fixture_str("story_ask_50649864.md")).expect("parse ask HN");
    assert_eq!(ask.id, 50649864);
    assert_eq!(ask.author.as_deref(), Some("dang"));
    assert!(ask.orig_url.is_none());
    assert!(!ask.comments.is_empty());

    let young = parse_story_md(&fixture_str("story_young_50661646.md")).expect("parse young");
    assert_eq!(young.id, 50661646);
    assert!(young.key_quote.is_some());
    assert!(young.comments.is_empty());
    assert!(young.comments_md.is_none());

    let papers =
        parse_daily_papers_json(&fixture_str("daily_papers_zh.json")).expect("parse papers");
    assert!(!papers.is_empty());
    let show = parse_hn_content_json(&fixture_str("hn_show_zh.json")).expect("parse show");
    assert!(!show.is_empty());
}

#[test]
fn bilingual_merge_trigram_search_and_short_cjk_fallback() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let today = Utc::now().format("%Y-%m-%d").to_string();
    let now_ts = Utc::now().timestamp();

    let en = parse_digest_md(&fixture_str("digest_en_2026-11-26.md")).unwrap();
    let zh = parse_digest_md(&fixture_str("digest_zh_2026-11-26.md")).unwrap();

    store
        .ingest_digest_entries(&today, "en", &en.entries, 1, now_ts)
        .unwrap();
    store
        .ingest_digest_entries(&today, "zh", &zh.entries, 1, now_ts)
        .unwrap();

    let hits_slug = store.search_skeptic("intel-one-mono", 30, 5).unwrap();
    assert_eq!(hits_slug[0].story.id, 50653667);
    assert!(hits_slug[0].story.title_en.is_some() && hits_slug[0].story.title_zh.is_some());

    let hits_cjk3 = store.search_skeptic("自托管", 30, 5).unwrap();
    assert!(hits_cjk3.iter().any(|h| h.story.id == 50660180));

    let hits_ver = store.search_skeptic("GPT-6.2", 30, 5).unwrap();
    assert!(hits_ver.iter().any(|h| h.story.id == 50651117));

    let hits_cjk2 = store.search_skeptic("计费", 30, 5).unwrap();
    assert!(hits_cjk2.iter().any(|h| h.story.id == 50651117));
}

#[test]
fn controversy_weighted_ranking_prioritizes_field_reports() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let today = Utc::now().format("%Y-%m-%d").to_string();
    let now_ts = Utc::now().timestamp();

    let entries = vec![
        DigestEntry {
            id: 1001,
            rank: 1,
            title: "AcmeDB 2.0 正式发布，官方宣称性能提升十倍".into(),
            score: 520,
            comments_count: 18,
            orig_url: Some("https://acmedb.io/blog/v2".into()),
            orig_domain: Some("acmedb.io".into()),
            summary: "AcmeDB 发布了 2.0 版本宣传公告。".into(),
        },
        DigestEntry {
            id: 1002,
            rank: 2,
            title: "AcmeDB 在高并发写入下出现静默数据损坏与计费陷阱".into(),
            score: 165,
            comments_count: 310,
            orig_url: Some("https://eng.example.com/acmedb-postmortem".into()),
            orig_domain: Some("eng.example.com".into()),
            summary: "生产环境复盘 AcmeDB WAL 截断漏洞与基准测试水分。".into(),
        },
    ];

    store
        .ingest_digest_entries(&today, "zh", &entries, 1, now_ts)
        .unwrap();

    let hits = store.search_skeptic("AcmeDB", 30, 5).unwrap();
    assert_eq!(hits[0].story.id, 1002);
}

#[test]
fn slot_pinning_checkbox_hydration_and_self_write_loop_guard() {
    let story_fixture = fixture_str("story_external_50646108.md");
    let fetch_counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = Arc::clone(&fetch_counter);

    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", server.server_addr().to_ip().unwrap());

    let handle = thread::spawn(move || {
        if let Some(req) = server.incoming_requests().next() {
            if req.url() == "/zh/story/50646108.md" {
                counter_clone.fetch_add(1, Ordering::SeqCst);
                let etag_hdr = Header::from_bytes(&b"ETag"[..], &b"\"tag-50646108\""[..]).unwrap();
                let _ =
                    req.respond(Response::from_string(story_fixture.clone()).with_header(etag_hdr));
            } else {
                let _ = req.respond(Response::empty(StatusCode(404)));
            }
        }
    });

    let tmp = TempDir::new().unwrap();
    let mut cfg = test_config(&tmp, &addr);
    cfg.morning_min_stories = 1;
    let store = Store::open(&cfg.db_path()).unwrap();
    let client = ZeliClient::new(&cfg).unwrap();
    let mut guard = SelfWriteGuard::new();
    let date = "2026-11-26";
    let now_ts = Utc::now().timestamp();

    let batch1 = vec![
        DigestEntry {
            id: 50646108,
            rank: 1,
            title: "Rust 编译器形式化验证突破".into(),
            score: 120,
            comments_count: 40,
            orig_url: Some("https://github.com/example/a".into()),
            orig_domain: Some("github.com/example/a".into()),
            summary: "第一批头版文章 A。".into(),
        },
        DigestEntry {
            id: 50646109,
            rank: 2,
            title: "Linux kernel 存储栈调度优化".into(),
            score: 100,
            comments_count: 30,
            orig_url: Some("https://github.com/example/b".into()),
            orig_domain: Some("github.com/example/b".into()),
            summary: "第一批二条文章 B。".into(),
        },
    ];
    store
        .ingest_digest_entries(date, "zh", &batch1, 1, now_ts)
        .unwrap();

    let today_path = cfg.today_md_path();
    let stories_v1 = ensure_buckets_pinned(&store, date, &cfg.triage).unwrap();
    let md_v1 = render_briefing_markdown(date, &stories_v1, &cfg.triage, &cfg.base_url);
    assert_eq!(
        atomic_write_if_changed(&today_path, &md_v1, &mut guard).unwrap(),
        WriteOutcome::Written
    );
    assert_eq!(
        atomic_write_if_changed(&today_path, &md_v1, &mut guard).unwrap(),
        WriteOutcome::Unchanged
    );

    let user_edited = md_v1.replace(
        "- [ ] 展开社区高赞长评 #hn-50646108",
        "- [x] 展开社区高赞长评 #hn-50646108",
    );
    fs::write(&today_path, &user_edited).unwrap();

    let hydrated =
        reconcile_briefing_file(&store, Some(&client), &cfg, date, &today_path, &mut guard)
            .unwrap();
    assert_eq!(hydrated, 1);
    assert_eq!(fetch_counter.load(Ordering::SeqCst), 1);

    let after_hydrate = fs::read_to_string(&today_path).unwrap();
    assert!(after_hydrate.contains("<details open>"));
    assert!(after_hydrate.contains("nickysielicki"));

    let loop_check =
        reconcile_briefing_file(&store, Some(&client), &cfg, date, &today_path, &mut guard)
            .unwrap();
    assert_eq!(loop_check, 0);

    let slot2 = store.next_edition_slot(date).unwrap();
    let batch2 = vec![
        DigestEntry {
            id: 50646109,
            rank: 1,
            title: "Linux kernel 存储栈调度优化".into(),
            score: 999,
            comments_count: 450,
            orig_url: Some("https://github.com/example/b".into()),
            orig_domain: Some("github.com/example/b".into()),
            summary: "第一批二条文章 B。".into(),
        },
        DigestEntry {
            id: 50646110,
            rank: 2,
            title: "SQLite WAL 并发吞吐新补丁".into(),
            score: 600,
            comments_count: 90,
            orig_url: Some("https://github.com/example/c".into()),
            orig_domain: Some("github.com/example/c".into()),
            summary: "第二批新晋文章 C。".into(),
        },
    ];
    store
        .ingest_digest_entries(date, "zh", &batch2, slot2, now_ts + 3600)
        .unwrap();

    let stories_v2 = ensure_buckets_pinned(&store, date, &cfg.triage).unwrap();
    let md_v2 = render_briefing_markdown(date, &stories_v2, &cfg.triage, &cfg.base_url);
    let pos_a = md_v2.find("#hn-50646108").unwrap();
    let pos_b = md_v2.find("#hn-50646109").unwrap();
    let pos_c = md_v2.find("#hn-50646110").unwrap();
    assert!(pos_a < pos_b && pos_b < pos_c);
    assert!(md_v2.contains("▲ 999 · 💬 450"));
    assert!(md_v2.contains("`[印次 #2]`"));
    assert!(md_v2.contains("- [x] 展开社区高赞长评 #hn-50646108"));

    handle.join().unwrap();
}

#[test]
fn handles_404_backoff_etag_304_and_spoofed_ua_rejection() {
    let bad_cfg = AppConfig {
        user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 Chrome/130.0.0.0 Safari/537.36".into(),
        ..AppConfig::default()
    };
    assert!(bad_cfg.validate_user_agent().is_err());

    let young_md = fixture_str("story_young_50661646.md");
    let mature_md = fixture_str("story_external_50646108.md")
        .replace("submitted 2026-11-25", "submitted 2026-11-01");

    let hits_404 = Arc::new(AtomicUsize::new(0));
    let hits_404_clone = Arc::clone(&hits_404);
    let saw_if_none_match = Arc::new(AtomicUsize::new(0));
    let inm_clone = Arc::clone(&saw_if_none_match);

    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", server.server_addr().to_ip().unwrap());

    let handle = thread::spawn(move || {
        for _ in 0..4 {
            let req = server.recv().unwrap();
            let url = req.url().to_string();
            if url == "/zh/story/404000.md" {
                hits_404_clone.fetch_add(1, Ordering::SeqCst);
                let _ = req.respond(Response::empty(StatusCode(404)));
            } else if url == "/zh/story/50661646.md" {
                let has_inm = req
                    .headers()
                    .iter()
                    .any(|h| h.field.equiv("If-None-Match") && h.value.as_str() == "\"v1\"");
                if has_inm {
                    inm_clone.fetch_add(1, Ordering::SeqCst);
                    let _ = req.respond(Response::empty(StatusCode(304)));
                } else {
                    let hdr = Header::from_bytes(&b"ETag"[..], &b"\"v1\""[..]).unwrap();
                    let _ = req.respond(Response::from_string(young_md.clone()).with_header(hdr));
                }
            } else if url == "/zh/story/50646108.md" {
                let hdr = Header::from_bytes(&b"ETag"[..], &b"\"v-sealed\""[..]).unwrap();
                let _ = req.respond(Response::from_string(mature_md.clone()).with_header(hdr));
            }
        }
    });

    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, &addr);
    let store = Store::open(&cfg.db_path()).unwrap();
    let client = ZeliClient::new(&cfg).unwrap();
    let now_ts = Utc::now().timestamp();

    store
        .ingest_digest_entries(
            "2026-11-26",
            "zh",
            &[DigestEntry {
                id: 404000,
                rank: 1,
                title: "Brand new unmaterialized story".into(),
                score: 10,
                comments_count: 1,
                orig_url: None,
                orig_domain: None,
                summary: "Pending".into(),
            }],
            1,
            now_ts,
        )
        .unwrap();

    let _ = client
        .hydrate_story(&store, 404000, 2000, 36, false)
        .unwrap();
    let _ = client
        .hydrate_story(&store, 404000, 2000, 36, false)
        .unwrap();
    assert_eq!(hits_404.load(Ordering::SeqCst), 1);

    // In a fresh edition, so that it is still worth asking again.
    let young = entry(50661646, 1, "Young", "Pending");
    store
        .ingest_digest_entries(&days_ago(0), "zh", &[young], 1, now_ts)
        .unwrap();
    let st1 = client
        .hydrate_story(&store, 50661646, 2000, 36, false)
        .unwrap();
    assert_eq!(st1, HydrationState::SummaryReady);
    let st2 = client
        .hydrate_story(&store, 50661646, 2000, 36, false)
        .unwrap();
    assert_eq!(st2, HydrationState::SummaryReady);
    assert_eq!(saw_if_none_match.load(Ordering::SeqCst), 1);

    let st3 = client
        .hydrate_story(&store, 50646108, 2000, 36, false)
        .unwrap();
    assert_eq!(st3, HydrationState::Sealed);

    handle.join().unwrap();
}

#[test]
fn stdio_mcp_jsonrpc_handshake_and_tools_roundtrip() {
    let story_fixture = fixture_str("story_external_50646108.md");
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let client = ZeliClient::new(&cfg).unwrap();
    let today = Utc::now().format("%Y-%m-%d").to_string();
    let now_ts = Utc::now().timestamp();

    store
        .ingest_digest_entries(
            &today,
            "zh",
            &[DigestEntry {
                id: 50646108,
                rank: 1,
                title: "OpenAI与Anthropic证明ω=9/4".into(),
                score: 1718,
                comments_count: 1555,
                orig_url: Some("https://scottaaronson.blog/?p=10379".into()),
                orig_domain: Some("scottaaronson.blog".into()),
                summary: "矩阵乘法指数与复杂性下界讨论。".into(),
            }],
            1,
            now_ts,
        )
        .unwrap();
    // Hydrated earlier through a `today.md` checkbox; `audit` itself never fetches Zeli pages.
    let detail = parse_story_md(&story_fixture).unwrap();
    store.apply_story_detail(&detail, None, 36, now_ts).unwrap();
    let papers = parse_daily_papers_json(&fixture_str("daily_papers_zh.json")).unwrap();
    store.ingest_papers(&today, &papers, now_ts).unwrap();

    let requests = [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2024-11-05" } }),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "hn_skeptic_audit", "arguments": { "subject": "吹哨人", "days": 30 } } }),
        json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": "hn_recent_radar", "arguments": { "kind": "papers", "days": 365 } } }),
        json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": { "name": "hn_skeptic_audit", "arguments": { "subject": "nonexistent-phantom-lib-xyz", "days": 30 } } }),
    ];

    let input_stream = requests
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let mut output_buf: Vec<u8> = Vec::new();

    serve_mcp_stdio(
        Cursor::new(input_stream.into_bytes()),
        &mut output_buf,
        &store,
        Some(&client),
        &cfg,
    )
    .unwrap();

    let lines: Vec<Value> = String::from_utf8(output_buf)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();

    assert_eq!(lines.len(), 5);
    assert_eq!(lines[0]["result"]["serverInfo"]["name"], "pressrun");
    assert_eq!(
        lines[0]["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert!(lines[2]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("## 点名评论"));
    assert!(lines[3]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Real2SimLab"));
    assert!(lines[4]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("零匹配"));
}

#[test]
fn generates_escaped_macos_launchd_plist() {
    let spec = LaunchdSpec {
        label: DEFAULT_LAUNCHD_LABEL.to_string(),
        bin_path: PathBuf::from("/opt/homebrew/bin/pressrun"),
        data_dir: PathBuf::from("/var/tmp/pressrun_data"),
        briefings_dir: PathBuf::from("/var/tmp/R&D <Briefings>"),
        log_dir: PathBuf::from("/var/tmp/pressrun_logs"),
        config_path: Some(PathBuf::from("/var/tmp/config.toml")),
        interval_secs: 300,
        with_radar: true,
    };

    let xml = render_launchd_plist(&spec);
    assert!(xml.contains("<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\""));
    assert!(xml.contains("<string>local.pressrun.daemon</string>"));
    assert!(xml.contains("<string>/var/tmp/R&amp;D &lt;Briefings&gt;</string>"));
    assert!(xml.contains("<string>900</string>"));
    assert!(xml.contains("<string>Background</string>"));
    assert!(!xml.contains('~'));
}

#[test]
fn morning_carryover_window_populates_sparse_utc_mornings_and_hydrates_carryover_checkbox() {
    let ask_fixture = fixture_str("story_ask_50649864.md");
    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", server.server_addr().to_ip().unwrap());

    let handle = thread::spawn(move || {
        if let Ok(req) = server.recv() {
            if req.url() == "/zh/story/50649864.md" {
                let _ = req.respond(Response::from_string(ask_fixture));
            } else {
                let _ = req.respond(Response::empty(StatusCode(404)));
            }
        }
    });

    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, &addr);
    let store = Store::open(&cfg.db_path()).unwrap();
    let client = ZeliClient::new(&cfg).unwrap();
    let mut guard = SelfWriteGuard::new();
    let now_ts = Utc::now().timestamp();

    store
        .ingest_digest_entries(
            "2026-11-26",
            "zh",
            &[DigestEntry {
                id: 50649864,
                rank: 1,
                title: "Linux kernel 与 Ask HN 排名算法深度排查".into(),
                score: 402,
                comments_count: 154,
                orig_url: None,
                orig_domain: None,
                summary: "昨日焦点复盘。".into(),
            }],
            1,
            now_ts - 86400,
        )
        .unwrap();

    store
        .ingest_digest_entries(
            "2026-11-27",
            "zh",
            &[DigestEntry {
                id: 50662322,
                rank: 1,
                title: "今日清晨新帖".into(),
                score: 55,
                comments_count: 24,
                orig_url: Some("https://example.com/new".into()),
                orig_domain: Some("example.com".into()),
                summary: "清晨刚上榜的新帖。".into(),
            }],
            1,
            now_ts,
        )
        .unwrap();

    let today_stories = ensure_buckets_pinned(&store, "2026-11-27", &cfg.triage).unwrap();
    let carryover = load_morning_carryover(&store, &cfg, "2026-11-27", &today_stories)
        .unwrap()
        .expect("should load yesterday carryover when today has < 15 stories");
    assert_eq!(carryover.0, "2026-11-26");
    assert_eq!(carryover.1.len(), 1);

    let today_path = cfg.today_md_path();
    let md = render_briefing_with_carryover(
        "2026-11-27",
        &today_stories,
        Some(&carryover.0),
        &carryover.1,
        &cfg.triage,
        &cfg.base_url,
    );
    assert!(md.contains("昨日封板余温 · 24h 晨间延续 (2026-11-26)"));
    atomic_write_if_changed(&today_path, &md, &mut guard).unwrap();

    let edited = md.replace(
        "- [ ] 展开社区高赞长评 #hn-50649864",
        "- [x] 展开社区高赞长评 #hn-50649864",
    );
    fs::write(&today_path, edited).unwrap();

    let hydrated = reconcile_briefing_file(
        &store,
        Some(&client),
        &cfg,
        "2026-11-27",
        &today_path,
        &mut guard,
    )
    .unwrap();
    assert_eq!(hydrated, 1);
    let updated_md = fs::read_to_string(&today_path).unwrap();
    assert!(updated_md.contains("koolba"));
    assert!(updated_md.contains("昨日封板余温 · 24h 晨间延续 (2026-11-26)"));

    handle.join().unwrap();
}

#[test]
fn daemon_lock_exponential_backoff_and_copytruncate_log_rotation() {
    let tmp = TempDir::new().unwrap();
    let lock_path = tmp.path().join("pressrun.daemon.lock");

    assert!(probe_active_daemon_pid(&lock_path).is_none());
    let lock1 = DaemonLock::acquire(&lock_path).expect("first daemon lock succeeds");
    assert_eq!(
        probe_active_daemon_pid(&lock_path),
        Some(Some(std::process::id()))
    );
    assert!(
        DaemonLock::acquire(&lock_path).is_err(),
        "concurrent second daemon must be blocked by flock"
    );
    drop(lock1);
    assert!(probe_active_daemon_pid(&lock_path).is_none());
    let _lock2 = DaemonLock::acquire(&lock_path).expect("lock re-acquirable after drop");

    let mut sched = SyncScheduler::new(3600, 1_000);
    assert!(!sched.is_due(4_599));
    assert!(sched.is_due(4_600));

    assert_eq!(sched.record_failure(4_600), 15);
    assert!(!sched.is_due(4_614));
    assert!(sched.is_due(4_615));

    assert_eq!(sched.record_failure(4_615), 60);
    assert_eq!(sched.record_failure(4_675), 240);
    assert_eq!(sched.record_failure(4_915), 300);

    sched.record_success(5_000);
    assert_eq!(sched.consecutive_failures(), 0);
    assert!(!sched.is_due(8_599));
    assert!(sched.is_due(8_600));

    let log_dir = tmp.path().join("logs");
    fs::create_dir_all(&log_dir).unwrap();
    let err_log = log_dir.join("pressrun.err.log");
    let big_payload = vec![b'A'; 180 * 1024];
    fs::write(&err_log, &big_payload).unwrap();

    let rotated = rotate_logs_if_needed(&log_dir, 100 * 1024).unwrap();
    assert_eq!(rotated, 1);
    assert!(err_log.metadata().unwrap().len() <= 64 * 1024);
    assert!(log_dir.join("pressrun.err.log.1").exists());
}

#[test]
fn fsevents_vim_atomic_rename_events_and_short_token_recency_ordering() {
    let tmp = TempDir::new().unwrap();
    let today_path = tmp.path().join("today.md");

    let rename_ev = Event {
        kind: EventKind::Modify(ModifyKind::Name(RenameMode::To)),
        paths: vec![today_path.clone()],
        attrs: Default::default(),
    };
    let any_ev = Event {
        kind: EventKind::Any,
        paths: vec![today_path.clone()],
        attrs: Default::default(),
    };
    let access_ev = Event {
        kind: EventKind::Access(notify::event::AccessKind::Read),
        paths: vec![today_path.clone()],
        attrs: Default::default(),
    };

    assert!(is_relevant_briefing_event(&rename_ev, &today_path));
    assert!(is_relevant_briefing_event(&any_ev, &today_path));
    assert!(!is_relevant_briefing_event(&access_ev, &today_path));

    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let old_date = (Utc::now().date_naive() - chrono::Duration::days(40))
        .format("%Y-%m-%d")
        .to_string();
    let recent_date = Utc::now().format("%Y-%m-%d").to_string();
    let now_ts = Utc::now().timestamp();

    let old_entries: Vec<DigestEntry> = (1..=65)
        .map(|i| DigestEntry {
            id: 20_000 + i,
            rank: i as u32,
            title: format!("早期死锁案例分析 #{i}"),
            score: 30,
            comments_count: 5,
            orig_url: None,
            orig_domain: None,
            summary: "旧记录".into(),
        })
        .collect();
    store
        .ingest_digest_entries(&old_date, "zh", &old_entries, 1, now_ts - 86400 * 40)
        .unwrap();

    store
        .ingest_digest_entries(
            &recent_date,
            "zh",
            &[DigestEntry {
                id: 99_999,
                rank: 1,
                title: "今日最新死锁复盘与修复".into(),
                score: 210,
                comments_count: 180,
                orig_url: None,
                orig_domain: None,
                summary: "最新高争议死锁报告".into(),
            }],
            1,
            now_ts,
        )
        .unwrap();

    let hits = store.search_skeptic("死锁", 60, 3).unwrap();
    assert_eq!(
        hits[0].story.id, 99_999,
        "Short-token LIKE ORDER BY must retain recent stories even when >60 older matches exist"
    );
}

#[test]
fn mcp_content_length_header_framing_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let req_json = json!({
        "jsonrpc": "2.0",
        "id": 42,
        "method": "tools/call",
        "params": {
            "name": "hn_skeptic_audit",
            "arguments": { "subject": "ParallelLib", "days": 30 }
        }
    })
    .to_string();
    let framed_input = format!("Content-Length: {}\r\n\r\n{}", req_json.len(), req_json);
    let mut out_buf: Vec<u8> = Vec::new();
    serve_mcp_stdio(
        Cursor::new(framed_input.into_bytes()),
        &mut out_buf,
        &store,
        None,
        &cfg,
    )
    .unwrap();

    let out_str = String::from_utf8(out_buf).unwrap();
    assert!(
        out_str.starts_with("Content-Length: "),
        "Server must reply with Content-Length framing when client used Content-Length"
    );
    let (_, body_part) = out_str.split_once("\r\n\r\n").unwrap();
    let parsed: Value = serde_json::from_str(body_part).unwrap();
    assert_eq!(parsed["id"], 42);
}

// ============================================================================
// v0.3.0 Deep Audit Regression Suite (B1–B8 & C1–C4)
// ============================================================================

#[test]
fn b1_b5_midnight_rollover_throttle_non_clobbering_pre_sync_and_toctou_safety() {
    // 1. Midnight UTC rollover throttling: when upstream `/digest/latest.md` still serves yesterday
    // (`2026-11-27`) at `00:00:05 UTC` on `2026-11-28`, `should_sync` fires once and then throttles for 300s!
    let mut sched = SyncScheduler::new(3600, 10_000);
    assert!(sched.should_sync(10_005, None, "2026-11-28", "2026-11-27"));
    sched.record_sync_for_day(10_005, "2026-11-28", "2026-11-27");

    // 5 seconds later (`10_010`), must NOT spin in a busy-loop!
    assert!(!sched.should_sync(10_010, None, "2026-11-28", "2026-11-27"));
    assert!(!sched.should_sync(10_304, None, "2026-11-28", "2026-11-27"));
    // Exactly 300s later (`10_305`), rollover probe is allowed again
    assert!(sched.should_sync(10_305, None, "2026-11-28", "2026-11-27"));
    // Once upstream rolls over to `2026-11-28`, rollover probing stops completely until next scheduled hour
    sched.record_sync_for_day(10_305, "2026-11-28", "2026-11-28");
    assert!(!sched.should_sync(10_700, None, "2026-11-28", "2026-11-28"));

    // 2. Non-clobbering pre-sync checkbox ingest + TOCTOU `NotFound` resilience
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let mut guard = SelfWriteGuard::new();
    let now_ts = Utc::now().timestamp();

    store
        .ingest_digest_entries(
            "2026-11-26",
            "zh",
            &[DigestEntry {
                id: 88001,
                rank: 1,
                title: "离线断网保护测试帖".into(),
                score: 120,
                comments_count: 45,
                orig_url: None,
                orig_domain: None,
                summary: "确保断网时原有 today.md 不会被提前洗成空壳。".into(),
            }],
            1,
            now_ts,
        )
        .unwrap();

    let today_path = cfg.today_md_path();
    fs::create_dir_all(&cfg.briefings_dir).unwrap();
    let rich_yesterday_md = "# Yesterday Content\n- [x] 展开社区高赞长评 #hn-88001\n";
    fs::write(&today_path, rich_yesterday_md).unwrap();

    // `ingest_briefing_checkboxes_only` persists checkbox state to DB while leaving `today.md` byte-identical!
    ingest_briefing_checkboxes_only(&store, None, &cfg, &today_path, &guard).unwrap();
    assert!(store.get_story(88001).unwrap().unwrap().user_checked);
    assert_eq!(fs::read_to_string(&today_path).unwrap(), rich_yesterday_md);

    // TOCTOU race: calling `reconcile_briefing_file` on a vanished file returns `Ok(0)` without recreating/clobbering!
    let vanished_path = cfg.briefings_dir.join("vanished_mid_save.md");
    let res = reconcile_briefing_file(&store, None, &cfg, "2026-11-27", &vanished_path, &mut guard)
        .unwrap();
    assert_eq!(res, 0);
    assert!(!vanished_path.exists());
}

#[test]
fn b2_o_append_log_rotation_eliminates_sparse_nul_holes_and_preserves_utf8() {
    let tmp = TempDir::new().unwrap();
    let log_dir = tmp.path().join("logs");
    fs::create_dir_all(&log_dir).unwrap();
    let err_log = log_dir.join("pressrun.err.log");

    // Simulate `launchd` opening `StandardErrorPath` WITHOUT `.append(true)`
    let mut daemon_stderr = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&err_log)
        .unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        assert!(enable_fd_append_mode(daemon_stderr.as_raw_fd()));
    }

    // Write ~160 KiB of multi-byte Chinese log lines so kernel offset advances past 160 KiB
    let line = "[pressrun] 活字晨报后台守护进程完成双语增量同步与状态校验 ✅\n";
    while daemon_stderr.metadata().unwrap().len() < 160 * 1024 {
        daemon_stderr.write_all(line.as_bytes()).unwrap();
    }
    daemon_stderr.flush().unwrap();

    let rotated = rotate_logs_if_needed(&log_dir, 100 * 1024).unwrap();
    assert_eq!(rotated, 1);

    // Write a new line through the STILL-OPEN `daemon_stderr` descriptor!
    writeln!(daemon_stderr, "[pressrun] post-rotation clean append line").unwrap();
    daemon_stderr.flush().unwrap();

    let raw_bytes = fs::read(&err_log).unwrap();
    assert!(
        raw_bytes.len() <= 66 * 1024,
        "O_APPEND must prevent 160KiB sparse hole re-inflation; got {} bytes",
        raw_bytes.len()
    );
    assert!(
        !raw_bytes.contains(&0u8),
        "Rotated log file must contain zero NUL sparse-hole bytes"
    );
    let valid_utf8 = String::from_utf8(raw_bytes).expect("Rotated tail must be valid UTF-8");
    assert!(valid_utf8.starts_with("[pressrun]"));
    assert!(valid_utf8.contains("post-rotation clean append line"));
}

#[test]
fn b3_show_hn_radar_uses_item_time_utc_date_and_never_inflates_digest_edition_slots() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let now_ts = Utc::now().timestamp();
    let future_today = "2026-12-15";

    // Edition #1 on `2026-12-15`
    let slot1 = store.next_edition_slot(future_today).unwrap();
    assert_eq!(slot1, 1);
    store
        .ingest_digest_entries(
            future_today,
            "zh",
            &[DigestEntry {
                id: 910_001,
                rank: 1,
                title: "今日头版第一印次文章".into(),
                score: 200,
                comments_count: 50,
                orig_url: None,
                orig_domain: None,
                summary: "头版内容。".into(),
            }],
            slot1,
            now_ts,
        )
        .unwrap();

    // Poll `hn_show_zh.json` (timestamps in Nov 2026) 3 times in a row while `today` is `2026-12-15`
    let show_items = parse_hn_content_json(&fixture_str("hn_show_zh.json")).unwrap();
    for step in 0..3 {
        store
            .ingest_hn_json_items(future_today, &show_items, now_ts + step * 900)
            .unwrap();
    }

    // 1. Old Show HN items must NOT leak into `2026-12-15`'s `today.md` story list!
    let stories_today = store.list_stories_for_date(future_today).unwrap();
    assert_eq!(stories_today.len(), 1);
    assert_eq!(stories_today[0].id, 910_001);

    // 2. Next official digest slot on `2026-12-15` MUST be `2` (`[印次 #2]`), NOT inflated by radar!
    let slot2 = store.next_edition_slot(future_today).unwrap();
    assert_eq!(slot2, 2);

    // 3. Real `submitted_ts` was recorded from `item.time`
    let sample_show = store.get_story(show_items[0].id).unwrap().unwrap();
    assert_eq!(sample_show.submitted_ts, Some(show_items[0].time));
    assert_ne!(sample_show.first_seen_date, future_today);
}

#[test]
fn b4_mcp_oversized_content_length_rejected_without_oom() {
    let malicious = b"Content-Length: 99999999999\r\n\r\n{}";
    let mut cursor = Cursor::new(&malicious[..]);
    let res = read_next_rpc_frame(&mut cursor);
    assert!(
        res.is_err(),
        "Oversized Content-Length must fail cleanly before allocating buffer"
    );
}

#[test]
fn b6_balanced_parenthesis_urls_and_thematic_breaks_preserved() {
    let wiki_line =
        "▲ 312 · 💬 88 · [HN](https://news.ycombinator.com/item?id=777) · [original](https://en.wikipedia.org/wiki/Rust_(programming_language))";
    let links = extract_markdown_links(wiki_line);
    assert_eq!(
        links[1],
        (
            "original".to_string(),
            "https://en.wikipedia.org/wiki/Rust_(programming_language)".to_string()
        )
    );

    let tricky_story_md = "\
# Rust 内存模型解析

> Hacker News story 777888 · language: zh · submitted 2026-11-26

▲ 250 · by [alice](<https://news.ycombinator.com/user?id=alice>) · 💬 40

[original](https://en.wikipedia.org/wiki/Rust_(programming_language)) · [HN](<https://news.ycombinator.com/item?id=777888>)

## Summary

第一段核心论点。

---

第二段补充说明（中间出现了顶格分割线，绝不能提前截断后续评论区！）。

## HN discussion

### [bob](<https://news.ycombinator.com/item?id=777889>)

> 第一条高赞评论前半段。
---
> 第一条高赞评论后半段。

### [carol](<https://news.ycombinator.com/item?id=777890>)

> 第二条高赞评论完整保留！

---

## Cite

- Page: https://zeli.app/zh/story/777888
";
    let parsed = parse_story_md(tricky_story_md).unwrap();
    assert_eq!(
        parsed.orig_url.as_deref(),
        Some("https://en.wikipedia.org/wiki/Rust_(programming_language)")
    );
    assert!(parsed.summary.contains("第二段补充说明"));
    assert_eq!(parsed.comments.len(), 2);
    assert_eq!(parsed.comments[1].author, "carol");
}

#[test]
fn b7_conservative_maturity_prevents_premature_sealing_and_caches_commented_cooldown() {
    // Story submitted on `2026-11-26` (potentially at `23:55 UTC`):
    // At `2026-11-28 01:00:00 UTC` (~25h05m old), conservative `23:59:59 UTC` bound says ~25h < 36h -> NOT mature!
    let ts_25h_after_eod = NaiveDate::from_ymd_opt(2026, 11, 28)
        .unwrap()
        .and_hms_opt(1, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp();
    assert!(!is_story_mature(
        None,
        Some("2026-11-26"),
        36,
        ts_25h_after_eod
    ));

    // At `2026-11-28 13:00:00 UTC` (>=37h even for a `23:59:59 UTC` post), it IS mature!
    let ts_37h_after_eod = NaiveDate::from_ymd_opt(2026, 11, 28)
        .unwrap()
        .and_hms_opt(13, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp();
    assert!(is_story_mature(
        None,
        Some("2026-11-26"),
        36,
        ts_37h_after_eod
    ));

    // Exact Unix timestamp check (`submitted_ts`)
    assert!(!is_story_mature(
        Some(1_000_000),
        Some("2026-11-01"),
        36,
        1_000_000 + 36 * 3600 - 1
    ));
    assert!(is_story_mature(
        Some(1_000_000),
        Some("2026-11-01"),
        36,
        1_000_000 + 36 * 3600
    ));

    // Verify commented `SummaryReady` story gets 900s `next_retry_at` cooldown
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let today_str = Utc::now().format("%Y-%m-%d").to_string();
    let now_ts = Utc::now().timestamp();

    let fresh_with_comments = fixture_str("story_external_50646108.md")
        .replace("submitted 2026-11-25", &format!("submitted {today_str}"));
    let parsed = parse_story_md(&fresh_with_comments).unwrap();
    let st = store
        .apply_story_detail(&parsed, Some("\"etag-fresh\""), 36, now_ts)
        .unwrap();
    assert_eq!(st, HydrationState::SummaryReady);
    let saved = store.get_story(50646108).unwrap().unwrap();
    assert_eq!(saved.next_retry_at, now_ts + 900);
}

#[test]
fn b8_c2_algolia_anchor_entities_comment_mentions_and_offline_cache() {
    // 1. Truncated HN `<a href>` anchor + hex/dec entities preserved cleanly
    let raw_hn_html = "<p>See <a href=\"https://github.com/tokio-rs/tokio/issues/6789#issuecomment-42\" rel=\"nofollow\">https://github.com/tokio-rs/tokio/iss...</a> &#x2019;s postmortem &#8212; we hit 100% CPU.</p>";
    let cleaned = strip_hn_html(raw_hn_html);
    assert!(
        cleaned.contains("https://github.com/tokio-rs/tokio/issues/6789#issuecomment-42"),
        "Full href URL must replace HN's truncated display text: {cleaned}"
    );
    assert!(cleaned.contains('’') && cleaned.contains('—'));

    // 2. One `tags=comment` request; the result is cached in SQLite for `--offline` replay.
    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", server.server_addr().to_ip().unwrap());

    let handle = thread::spawn(move || {
        let Ok(req) = server.recv() else { return };
        let url = req.url().to_string();
        if url.contains("tags=comment") {
            let payload = json!({
                "hits": [{
                    "objectID": "50111222",
                    "author": "storage_sre",
                    "story_id": 50111000,
                    "story_title": "Ask HN: Which Rust crate burned you in production?",
                    "created_at": "2026-11-22T08:00:00Z",
                    "comment_text": "<p>obscure-pool-rs deadlocked under idle TCP keepalive drops; see <a href=\"https://example.org/full/postmortem/report\">https://example.org/full/pos...</a></p>"
                }]
            });
            let _ = req.respond(Response::from_string(payload.to_string()));
        }
    });

    let tmp = TempDir::new().unwrap();
    let mut cfg = test_config(&tmp, &addr);
    cfg.algolia_fallback = true;
    let store = Store::open(&cfg.db_path()).unwrap();
    let client = ZeliClient::new(&cfg).unwrap();

    let online_report =
        build_skeptic_audit_report(&store, Some(&client), &cfg, "obscure-pool-rs", 90).unwrap();
    assert!(online_report.contains("Ask HN: Which Rust crate burned you in production?"));
    assert!(online_report.contains("storage_sre"));
    assert!(online_report.contains("https://example.org/full/postmortem/report"));

    handle.join().unwrap();

    // Server is now shut down (`--offline` mode with `client = None`): cached bundle replays from SQLite!
    let offline_report =
        build_skeptic_audit_report(&store, None, &cfg, "obscure-pool-rs", 90).unwrap();
    assert!(offline_report.contains("本地 SQLite 缓存"));
    assert!(offline_report.contains("storage_sre"));
}

#[test]
fn c1_c3_c4_compound_slash_tokens_like_escape_sticky_bookmarks_papers_and_prune() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let mut store = Store::open(&cfg.db_path()).unwrap();
    let mut guard = SelfWriteGuard::new();
    let today = Utc::now().format("%Y-%m-%d").to_string();
    let old_date = (Utc::now().date_naive() - chrono::Duration::days(120))
        .format("%Y-%m-%d")
        .to_string();
    let now_ts = Utc::now().timestamp();

    store
        .ingest_digest_entries(
            &today,
            "en",
            &[DigestEntry {
                id: 600_001,
                rank: 1,
                title: "Why we migrated our Rust storage proxy off Tokio async mutexes".into(),
                score: 340,
                comments_count: 260,
                orig_url: Some("https://blog.example.com/tokio-mutex".into()),
                orig_domain: Some("blog.example.com".into()),
                summary: "Production latency spikes caused by task starvation.".into(),
            }],
            1,
            now_ts,
        )
        .unwrap();

    // Old stories (`120` days ago): one bookmarked, one unbookmarked
    store
        .ingest_digest_entries(
            &old_date,
            "zh",
            &[
                DigestEntry {
                    id: 500_001,
                    rank: 1,
                    title: "百日前已收藏经典架构复盘".into(),
                    score: 400,
                    comments_count: 150,
                    orig_url: None,
                    orig_domain: None,
                    summary: "应当在 prune 时永久保留。".into(),
                },
                DigestEntry {
                    id: 500_002,
                    rank: 2,
                    title: "百日前普通未收藏快讯".into(),
                    score: 40,
                    comments_count: 5,
                    orig_url: None,
                    orig_domain: None,
                    summary: "应当在 prune 时被清理。".into(),
                },
            ],
            1,
            now_ts - 120 * 86400,
        )
        .unwrap();

    // C1a: Compound slash query `"rust/tokio"` splits cleanly and matches story `600_001`!
    let slash_hits = store.search_skeptic("rust/tokio", 30, 5).unwrap();
    assert_eq!(slash_hits.len(), 1);
    assert_eq!(slash_hits[0].story.id, 600_001);

    // C1b: Short wildcard query `"%"` escapes `%` via `ESCAPE '\'` instead of matching every row!
    let wildcard_hits = store.search_skeptic("%", 30, 5).unwrap();
    assert!(
        wildcard_hits.is_empty(),
        "Literal '%' query must not wildcard-match rows lacking '%'"
    );

    // C3: Daily Papers render in `today.md` and cross-reference in `build_skeptic_audit_report`
    let papers = parse_daily_papers_json(&fixture_str("daily_papers_zh.json")).unwrap();
    store.ingest_papers(&today, &papers, now_ts).unwrap();
    // Override `published_date` via ingest fallback check or list_papers_for_date
    let papers_for_report = store.search_radar_papers(Some("Real2Sim"), 365, 5).unwrap();
    assert!(!papers_for_report.is_empty());
    let paper_only_audit =
        build_skeptic_audit_report(&store, None, &cfg, "Real2SimLab", 365).unwrap();
    assert!(paper_only_audit.contains("关联开源论文信号"));

    let stories_today = ensure_buckets_pinned(&store, &today, &cfg.triage).unwrap();
    let full_md = render_briefing_full(
        &today,
        &stories_today,
        None,
        &[],
        &papers_for_report,
        &cfg.triage,
        &cfg.base_url,
    );
    assert!(full_md.contains("每日高赞 AI 工程论文 · Daily Papers"));

    // C4a: Sticky bookmarks (`saved.md`) survive folding `<details>` in `today.md`!
    let today_path = cfg.today_md_path();
    atomic_write_if_changed(&today_path, &full_md, &mut guard).unwrap();

    let checked_md = full_md.replace(
        "- [ ] 展开社区高赞长评 #hn-600001",
        "- [x] 展开社区高赞长评 #hn-600001",
    );
    fs::write(&today_path, checked_md).unwrap();
    reconcile_briefing_file(&store, None, &cfg, &today, &today_path, &mut guard).unwrap();
    assert!(cfg.saved_md_path().exists());
    assert!(fs::read_to_string(cfg.saved_md_path())
        .unwrap()
        .contains("#hn-600001"));

    // Now fold `<details>` back to `[ ]` in `today.md` -> `user_checked` becomes false, `bookmarked` stays true!
    let after_check = fs::read_to_string(&today_path).unwrap();
    let folded_back = after_check.replace(
        "- [x] 展开社区高赞长评 #hn-600001",
        "- [ ] 展开社区高赞长评 #hn-600001",
    );
    fs::write(&today_path, folded_back).unwrap();
    reconcile_briefing_file(&store, None, &cfg, &today, &today_path, &mut guard).unwrap();

    let st_600001 = store.get_story(600_001).unwrap().unwrap();
    assert!(!st_600001.user_checked);
    assert!(
        st_600001.bookmarked,
        "Folding comments in today.md must preserve sticky bookmark"
    );
    assert!(fs::read_to_string(&today_path)
        .unwrap()
        .contains("★ 已入收藏夹"));

    // Unchecking inside `saved.md` explicitly removes the bookmark
    let saved_raw = fs::read_to_string(cfg.saved_md_path()).unwrap();
    fs::write(
        cfg.saved_md_path(),
        saved_raw.replace("- [x] 已收藏 #hn-600001", "- [ ] 已收藏 #hn-600001"),
    )
    .unwrap();
    reconcile_saved_bookmarks_file(&store, &cfg, &mut guard).unwrap();
    assert!(!store.get_story(600_001).unwrap().unwrap().bookmarked);

    // C4b: Diagnostics & Prune preserve bookmarked old items (`500_001`) while deleting cold `500_002`!
    store.set_bookmarked(500_001, true).unwrap();
    let diag_before = store.collect_diagnostics().unwrap();
    assert_eq!(diag_before.total_stories, 3);
    assert_eq!(diag_before.bookmarked_stories, 1);

    let prune_stats = store.prune_old_records(90, now_ts).unwrap();
    assert_eq!(prune_stats.stories_deleted, 1);
    assert!(store.get_story(500_001).unwrap().is_some());
    assert!(store.get_story(500_002).unwrap().is_none());
}

// ============================================================================
// v0.4.0 Deep Review Closure Suite (R1–R10)
// ============================================================================

#[test]
fn r1_fts5_trigram_search_retains_newest_matches_beyond_120_older_rows() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let old_date = (Utc::now().date_naive() - chrono::Duration::days(60))
        .format("%Y-%m-%d")
        .to_string();
    let today = Utc::now().format("%Y-%m-%d").to_string();
    let now_ts = Utc::now().timestamp();

    let old_batch: Vec<DigestEntry> = (1..=130)
        .map(|i| DigestEntry {
            id: 10_000 + i,
            rank: i as u32,
            title: format!("Rust storage engine release note #{i}"),
            score: 45,
            comments_count: 4,
            orig_url: None,
            orig_domain: None,
            summary: "Routine minor changelog entry.".into(),
        })
        .collect();
    store
        .ingest_digest_entries(&old_date, "en", &old_batch, 1, now_ts - 60 * 86400)
        .unwrap();

    store
        .ingest_digest_entries(
            &today,
            "en",
            &[DigestEntry {
                id: 990_001,
                rank: 1,
                title: "Rust storage engine silent corruption postmortem under fsync failure"
                    .into(),
                score: 220,
                comments_count: 340,
                orig_url: Some("https://eng.example.org/rust-storage-postmortem".into()),
                orig_domain: Some("eng.example.org".into()),
                summary: "Detailed production postmortem.".into(),
            }],
            1,
            now_ts,
        )
        .unwrap();

    let hits = store.search_skeptic("Rust storage", 180, 3).unwrap();
    assert_eq!(
        hits[0].story.id, 990_001,
        "FTS5 query must order by recency/BM25 before LIMIT so recent postmortems are never truncated by >120 older rows"
    );
}

#[test]
fn r3_pending_checked_young_story_auto_hydrates_on_subsequent_refresh_despite_self_write_guard() {
    let young_md = fixture_str("story_young_50661646.md");
    let matured_with_comments = format!(
        "{young_md}\n\n## HN discussion\n\n### [storage_vet](<https://news.ycombinator.com/item?id=50669999>)\n\n> 企业级二手盘在 ZFS RAIDZ2 下实测年化故障率不到 1.4%。\n"
    );

    let call_num = Arc::new(AtomicUsize::new(0));
    let call_clone = Arc::clone(&call_num);
    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", server.server_addr().to_ip().unwrap());

    let handle = thread::spawn(move || {
        for _ in 0..2 {
            let Ok(req) = server.recv() else { break };
            let n = call_clone.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                let _ = req.respond(Response::from_string(young_md.clone()));
            } else {
                let _ = req.respond(Response::from_string(matured_with_comments.clone()));
            }
        }
    });

    let tmp = TempDir::new().unwrap();
    let mut cfg = test_config(&tmp, &addr);
    cfg.morning_min_stories = 1;
    let store = Store::open(&cfg.db_path()).unwrap();
    let client = ZeliClient::new(&cfg).unwrap();
    let mut guard = SelfWriteGuard::new();
    let date = &days_ago(1);
    let now_ts = Utc::now().timestamp();

    store
        .ingest_digest_entries(
            date,
            "zh",
            &[DigestEntry {
                id: 50661646,
                rank: 1,
                title: "Black Friday 硬盘价格飙升观察".into(),
                score: 180,
                comments_count: 65,
                orig_url: None,
                orig_domain: None,
                summary: "自托管存储成本分析。".into(),
            }],
            1,
            now_ts,
        )
        .unwrap();

    let today_path = cfg.today_md_path();
    let stories = ensure_buckets_pinned(&store, date, &cfg.triage).unwrap();
    let md0 = render_briefing_markdown(date, &stories, &cfg.triage, &cfg.base_url);
    atomic_write_if_changed(&today_path, &md0, &mut guard).unwrap();

    // User checks `[x]` while comments are NOT generated yet -> placeholder written, `SelfWriteGuard` armed!
    fs::write(
        &today_path,
        md0.replace(
            "- [ ] 展开社区高赞长评 #hn-50661646",
            "- [x] 展开社区高赞长评 #hn-50661646",
        ),
    )
    .unwrap();
    reconcile_briefing_file(&store, Some(&client), &cfg, date, &today_path, &mut guard).unwrap();
    let interim_md = fs::read_to_string(&today_path).unwrap();
    assert!(interim_md.contains("暂无评论译文"));
    assert!(guard.is_self_write(&today_path, &interim_md));

    // Scheduled background refresh runs WITHOUT user touching `today.md` again:
    let newly_ready =
        pressrun::briefing::hydrate_pending_checked_stories(&store, &client, &cfg).unwrap();
    assert_eq!(newly_ready, std::slice::from_ref(date));

    let refreshed_stories = ensure_buckets_pinned(&store, date, &cfg.triage).unwrap();
    let final_md = render_briefing_markdown(date, &refreshed_stories, &cfg.triage, &cfg.base_url);
    assert!(final_md.contains("storage_vet"));
    assert!(!final_md.contains("暂无评论译文"));

    handle.join().unwrap();
}

#[test]
fn r5_r6_prune_clears_synced_digests_partial_bilingual_retry_keeps_slot_and_cross_day_radar_preserved(
) {
    // 1. Prune clears `synced_digests` so old dates remain re-fetchable
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let mut store = Store::open(&cfg.db_path()).unwrap();
    let now_ts = Utc::now().timestamp();

    store
        .mark_digest_synced("2026-07-15", "zh", true, 50, now_ts - 130 * 86400)
        .unwrap();
    assert!(store
        .is_immutable_digest_synced("2026-07-15", "zh")
        .unwrap());

    let pruned = store.prune_old_records(30, now_ts).unwrap();
    assert_eq!(pruned.digests_deleted, 1);
    assert!(
        !store.is_immutable_digest_synced("2026-07-15", "zh").unwrap(),
        "Pruning old stories must also clear immutable synced_digests flag so historical syncs never yield empty files"
    );

    // 2. Cross-day Show HN radar item (`edition_slot = 0` on `2026-11-25`) is NOT stolen into `2026-11-26`
    let radar_ts = NaiveDate::from_ymd_opt(2026, 11, 25)
        .unwrap()
        .and_hms_opt(22, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp();
    store
        .ingest_hn_json_items(
            "2026-11-25",
            &[pressrun::parser::HnContentItem {
                id: 888_777,
                title: "Show HN: yesterday-radar-tool".into(),
                url: Some("https://github.com/example/yesterday-radar-tool".into()),
                time: radar_ts,
                by: Some("maker".into()),
                score: 42,
                descendants: 11,
                story_type: Some("show".into()),
                abstract_text: Some("Yesterday radar summary.".into()),
                quote: None,
                story_text: None,
            }],
            now_ts,
        )
        .unwrap();

    store
        .ingest_digest_entries(
            "2026-11-26",
            "zh",
            &[DigestEntry {
                id: 888_777,
                rank: 5,
                title: "Show HN: yesterday-radar-tool".into(),
                score: 150,
                comments_count: 60,
                orig_url: Some("https://github.com/example/yesterday-radar-tool".into()),
                orig_domain: Some("github.com/example/yesterday-radar-tool".into()),
                summary: "Graduated onto rolling digest.".into(),
            }],
            1,
            now_ts + 3600,
        )
        .unwrap();

    let kept = store.get_story(888_777).unwrap().unwrap();
    assert_eq!(
        kept.first_seen_date, "2026-11-25",
        "Prior-day radar story must stay in 2026-11-25 archive rather than jumping days"
    );

    // 3. Partial bilingual sync (`en` succeeds, `zh` fails with 502 then retries) keeps `edition_slot == 1`!
    let today_utc = Utc::now().format("%Y-%m-%d").to_string();
    let en_digest = format!(
        "# Hacker News Daily Digest · {today_utc}\n> language: en\n\n## 1. Shared Story\n▲ 100 · 💬 20 · [HN](https://news.ycombinator.com/item?id=710001)\nEnglish summary.\n"
    );
    let zh_digest = format!(
        "# Hacker News Daily Digest · {today_utc}\n> language: zh\n\n## 1. 共享文章\n▲ 102 · 💬 22 · [HN](https://news.ycombinator.com/item?id=710001)\n中文摘要。\n\n## 2. 中文补拉独有文章\n▲ 80 · 💬 15 · [HN](https://news.ycombinator.com/item?id=710002)\n同属第一印次。\n"
    );

    let zh_attempts = Arc::new(AtomicUsize::new(0));
    let zh_clone = Arc::clone(&zh_attempts);
    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", server.server_addr().to_ip().unwrap());

    let handle = thread::spawn(move || {
        for _ in 0..3 {
            let Ok(req) = server.recv() else { break };
            let url = req.url().to_string();
            if url == "/digest/latest.md" {
                let _ = req.respond(Response::from_string(en_digest.clone()));
            } else if url == "/zh/digest/latest.md" {
                let attempt = zh_clone.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    let _ = req.respond(Response::from_string("Bad Gateway").with_status_code(502));
                } else {
                    let _ = req.respond(Response::from_string(zh_digest.clone()));
                }
            }
        }
    });

    let cfg_live = test_config(&tmp, &addr);
    let client = ZeliClient::new(&cfg_live).unwrap();

    // Attempt 1: EN succeeds (`slot = 1`), ZH fails with 502
    assert!(client.sync_day(&store, &cfg_live, None, false).is_err());
    // Attempt 2 (retry): EN skips (already polled), ZH succeeds -> MUST join `slot = 1`!
    let resolved = client.sync_day(&store, &cfg_live, None, false).unwrap();
    assert_eq!(resolved, today_utc);

    let zh_only = store.get_story(710_002).unwrap().unwrap();
    assert_eq!(
        zh_only.edition_slot, 1,
        "Retried sibling locale on initial sync must join slot #1 instead of inflating to slot #2"
    );

    handle.join().unwrap();
}

#[test]
fn r7_r8_r9_r10_header_date_plist_home_utf8_cap_nested_brackets_case_anchors_and_safe_truncate() {
    // R7a: `parse_briefing_header_date` + `reconcile_briefing_file` preserves displayed historical date
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let mut guard = SelfWriteGuard::new();
    let now_ts = Utc::now().timestamp();

    store
        .ingest_digest_entries(
            "2026-11-20",
            "zh",
            &[DigestEntry {
                id: 333_111,
                rank: 1,
                title: "历史日期自描述测试帖".into(),
                score: 90,
                comments_count: 20,
                orig_url: None,
                orig_domain: None,
                summary: "历史内容。".into(),
            }],
            1,
            now_ts,
        )
        .unwrap();
    store
        .ingest_digest_entries(
            "2026-11-26",
            "zh",
            &[DigestEntry {
                id: 333_222,
                rank: 1,
                title: "最新日期干扰帖".into(),
                score: 95,
                comments_count: 25,
                orig_url: None,
                orig_domain: None,
                summary: "最新内容。".into(),
            }],
            1,
            now_ts,
        )
        .unwrap();

    let today_path = cfg.today_md_path();
    let hist_stories = ensure_buckets_pinned(&store, "2026-11-20", &cfg.triage).unwrap();
    let hist_md = render_briefing_markdown("2026-11-20", &hist_stories, &cfg.triage, &cfg.base_url);
    assert_eq!(
        pressrun::briefing::parse_briefing_header_date(&hist_md).as_deref(),
        Some("2026-11-20")
    );
    atomic_write_if_changed(&today_path, &hist_md, &mut guard).unwrap();

    fs::write(
        &today_path,
        hist_md.replace(
            "- [ ] 展开社区高赞长评 #hn-333111",
            "- [x] 展开社区高赞长评 #hn-333111",
        ),
    )
    .unwrap();
    // Even if caller passes wrong fallback date `"2026-11-26"`, `reconcile_briefing_file` honors `(2026-11-20)`!
    reconcile_briefing_file(&store, None, &cfg, "2026-11-26", &today_path, &mut guard).unwrap();
    let reconciled_md = fs::read_to_string(&today_path).unwrap();
    assert!(reconciled_md.contains("(2026-11-20)"));
    assert!(reconciled_md.contains("历史日期自描述测试帖"));
    assert!(!reconciled_md.contains("最新日期干扰帖"));

    // R7b: `launchd` plist includes `EnvironmentVariables.HOME` & shutdown signal flag works
    let spec = LaunchdSpec {
        label: DEFAULT_LAUNCHD_LABEL.to_string(),
        bin_path: PathBuf::from("/opt/homebrew/bin/pressrun"),
        data_dir: PathBuf::from("/var/tmp/pressrun_data"),
        briefings_dir: PathBuf::from("/var/tmp/Briefings"),
        log_dir: PathBuf::from("/var/tmp/pressrun_logs"),
        config_path: None,
        interval_secs: 3600,
        with_radar: true,
    };
    let plist_xml = render_launchd_plist(&spec);
    assert!(plist_xml.contains("<key>EnvironmentVariables</key>"));
    assert!(plist_xml.contains("<key>HOME</key>"));

    pressrun::daemon::install_shutdown_signal_handlers();
    assert!(!pressrun::daemon::is_shutdown_requested());
    pressrun::daemon::request_shutdown_for_test();
    assert!(pressrun::daemon::is_shutdown_requested());

    // v0.4.1: handlers are installed WITHOUT `SA_RESTART` so slow blocking reads return `EINTR`...
    #[cfg(unix)]
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        assert_eq!(
            libc::sigaction(libc::SIGTERM, std::ptr::null(), &mut current),
            0
        );
        assert_eq!(
            current.sa_flags & libc::SA_RESTART,
            0,
            "SIGTERM handler must not auto-restart interrupted syscalls"
        );
    }
    // ...and an `EINTR` surfacing mid-body while shutdown is pending aborts the read instead of retrying.
    struct InterruptedOnce(bool);
    impl std::io::Read for InterruptedOnce {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if !self.0 {
                self.0 = true;
                return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
            }
            let payload = b"late body";
            let n = payload.len().min(buf.len());
            buf[..n].copy_from_slice(&payload[..n]);
            Ok(n)
        }
    }
    let interrupted = pressrun::client::read_bounded_utf8_body(
        InterruptedOnce(false),
        1024,
        "https://example.test/slow",
    )
    .unwrap_err()
    .to_string();
    assert!(
        interrupted.contains("shutdown requested"),
        "got: {interrupted}"
    );
    pressrun::daemon::install_shutdown_signal_handlers();

    // R8: Multi-byte UTF-8 body exceeding cap mid-codepoint reports byte cap, NOT invalid UTF-8!
    let cjk_payload = "活字晨报守护进程"; // 8 × 3 = 24 bytes; cap = 10 cuts right inside 4th CJK char!
    let err = pressrun::client::read_bounded_utf8_body(
        Cursor::new(cjk_payload.as_bytes()),
        10,
        "https://example.test/cjk",
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("exceeded 10 bytes cap"),
        "Expected cap error rather than UTF-8 decode error, got: {err}"
    );

    // R9a: Preceding unlinked `[tag]` brackets never corrupt `[original](url)` label
    let links = extract_markdown_links(
        "[Ask HN] [2026] Read [original](https://en.wikipedia.org/wiki/Zig_(programming_language))",
    );
    assert_eq!(
        links[0],
        (
            "original".to_string(),
            "https://en.wikipedia.org/wiki/Zig_(programming_language)".to_string()
        )
    );

    // R9b: Mixed-case `<A HREF>` before `<a href>` preserves exact document order
    let mixed_anchors = "<A HREF=\"https://first.example/full/path/one\">https://first.ex...</A> vs <a href=\"https://second.example/full/path/two\">https://second.ex...</a>";
    let clean_anchors = strip_hn_html(mixed_anchors);
    let p1 = clean_anchors
        .find("https://first.example/full/path/one")
        .unwrap();
    let p2 = clean_anchors
        .find("https://second.example/full/path/two")
        .unwrap();
    assert!(p1 < p2);

    // R10: `truncate_markdown_safe` never leaves a half-open `[author](https://...` broken link
    let md_with_link =
        "前缀正常评论内容。 **[alice](https://news.ycombinator.com/item?id=50651547)** 后续内容";
    let safe_cut = pressrun::mcp::truncate_markdown_safe(md_with_link, 25);
    assert!(
        !safe_cut.contains("https://news.yco"),
        "Safe truncation must strip unclosed link construct: {safe_cut}"
    );
}

// ============================================================================
// v0.4.1 Convergence Suite (bookmarks, HTML/truncation, SQL push-down, cross-day, paths)
// ============================================================================

fn days_ago(n: i64) -> String {
    (Utc::now().date_naive() - chrono::Duration::days(n))
        .format("%Y-%m-%d")
        .to_string()
}

fn entry(id: i64, rank: u32, title: &str, summary: &str) -> DigestEntry {
    DigestEntry {
        id,
        rank,
        title: title.into(),
        score: 120,
        comments_count: 40,
        orig_url: None,
        orig_domain: None,
        summary: summary.into(),
    }
}

/// Serves a route table (matched by URL prefix) until idle for 3 seconds; unknown routes answer `404`.
fn spawn_route_server(routes: Vec<(String, String)>) -> (String, thread::JoinHandle<Vec<String>>) {
    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
    let handle = thread::spawn(move || {
        let mut seen = Vec::new();
        while let Ok(Some(req)) = server.recv_timeout(Duration::from_secs(3)) {
            let url = req.url().to_string();
            seen.push(url.clone());
            match routes
                .iter()
                .find(|(path, _)| url.starts_with(path.as_str()))
            {
                Some((_, body)) => {
                    let _ = req.respond(Response::from_string(body.clone()));
                }
                None => {
                    let _ = req.respond(Response::from_string("not found").with_status_code(404));
                }
            }
        }
        seen
    });
    (addr, handle)
}

fn write_cli_config(tmp: &TempDir, base_url: &str, backfill_delay_ms: u64) -> PathBuf {
    let path = tmp.path().join("config.toml");
    let toml = format!(
        "base_url = \"{base_url}\"\nalgolia_base_url = \"{base_url}\"\nalgolia_fallback = false\n\
         user_agent = \"pressrun-test/0.4.1 (+local-suite)\"\ndata_dir = \"{}\"\nbriefings_dir = \"{}\"\n\
         sync_timeout_ms = 3000\nmcp_hydration_timeout_ms = 1500\nbackfill_delay_ms = {backfill_delay_ms}\n",
        tmp.path().join("data").display(),
        tmp.path().join("briefings").display()
    );
    fs::write(&path, toml).unwrap();
    path
}

#[test]
fn v041_bookmark_state_machine_saved_ledger_redraw_and_prune() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let mut store = Store::open(&cfg.db_path()).unwrap();
    let mut guard = SelfWriteGuard::new();
    let today = Utc::now().format("%Y-%m-%d").to_string();
    let now_ts = Utc::now().timestamp();

    store
        .ingest_digest_entries(
            &today,
            "zh",
            &[entry(910_001, 1, "收藏状态机测试帖", "用于验证收藏跃迁。")],
            1,
            now_ts,
        )
        .unwrap();
    let stories = ensure_buckets_pinned(&store, &today, &cfg.triage).unwrap();
    let today_path = cfg.today_md_path();
    let md = render_briefing_markdown(&today, &stories, &cfg.triage, &cfg.base_url);
    atomic_write_if_changed(&today_path, &md, &mut guard).unwrap();

    // 1. `[x]` in today.md (0 -> 1) auto-bookmarks.
    fs::write(
        &today_path,
        md.replace(
            "- [ ] 展开社区高赞长评 #hn-910001",
            "- [x] 展开社区高赞长评 #hn-910001",
        ),
    )
    .unwrap();
    reconcile_briefing_file(&store, None, &cfg, &today, &today_path, &mut guard).unwrap();
    assert!(store.get_story(910_001).unwrap().unwrap().bookmarked);

    // 2. Un-bookmark in saved.md while today.md still shows `[x]`: no resurrection on later reconciles.
    let saved_path = cfg.saved_md_path();
    let saved_raw = fs::read_to_string(&saved_path).unwrap();
    fs::write(
        &saved_path,
        saved_raw.replace("- [x] 已收藏 #hn-910001", "- [ ] 已收藏 #hn-910001"),
    )
    .unwrap();
    assert!(reconcile_saved_bookmarks_file(&store, &cfg, &mut guard).unwrap());
    assert!(!store.get_story(910_001).unwrap().unwrap().bookmarked);

    // A user edit elsewhere in today.md (still `[x]`) must NOT re-bookmark the story.
    let still_checked = fs::read_to_string(&today_path).unwrap();
    fs::write(&today_path, format!("{still_checked}\n")).unwrap();
    reconcile_briefing_file(&store, None, &cfg, &today, &today_path, &mut guard).unwrap();
    let st = store.get_story(910_001).unwrap().unwrap();
    assert!(st.user_checked);
    assert!(
        !st.bookmarked,
        "Repeated [x] in today.md must not resurrect a bookmark removed in saved.md"
    );

    // 3. Fold in today.md (badge appears because bookmarked && !checked), then remove the bookmark in
    //    saved.md: a plain reconcile is short-circuited by the self-write guard, a forced redraw is not.
    store.set_bookmarked(910_001, true).unwrap();
    let cur = fs::read_to_string(&today_path).unwrap();
    fs::write(
        &today_path,
        cur.replace(
            "- [x] 展开社区高赞长评 #hn-910001",
            "- [ ] 展开社区高赞长评 #hn-910001",
        ),
    )
    .unwrap();
    reconcile_briefing_file(&store, None, &cfg, &today, &today_path, &mut guard).unwrap();
    assert!(fs::read_to_string(&today_path)
        .unwrap()
        .contains("★ 已入收藏夹"));

    store.set_bookmarked(910_001, false).unwrap();
    reconcile_briefing_file(&store, None, &cfg, &today, &today_path, &mut guard).unwrap();
    assert!(
        fs::read_to_string(&today_path)
            .unwrap()
            .contains("★ 已入收藏夹"),
        "Precondition: the self-write guard short-circuits an unchanged today.md"
    );
    pressrun::briefing::force_redraw_briefing_file(
        &store,
        None,
        &cfg,
        &today,
        &today_path,
        &mut guard,
    )
    .unwrap();
    assert!(!fs::read_to_string(&today_path)
        .unwrap()
        .contains("★ 已入收藏夹"));

    // 4. `reconcile_briefing_file` on saved.md only syncs bookmarks and never renders a briefing into it.
    store.set_bookmarked(910_001, true).unwrap();
    reconcile_saved_bookmarks_file(&store, &cfg, &mut guard).unwrap();
    let ledger = fs::read_to_string(&saved_path).unwrap();
    fs::write(
        &saved_path,
        ledger.replace("- [x] 已收藏 #hn-910001", "- [ ] 已收藏 #hn-910001"),
    )
    .unwrap();
    reconcile_briefing_file(&store, None, &cfg, &today, &saved_path, &mut guard).unwrap();
    let after = fs::read_to_string(&saved_path).unwrap();
    assert!(after.starts_with("# Pressrun 永久收藏夹"));
    assert!(!after.contains("活字晨报"));
    assert!(!store.get_story(910_001).unwrap().unwrap().bookmarked);

    // 5. Prune drops expired un-bookmarked rows even with a legacy `user_checked = 1`.
    let old = days_ago(200);
    store
        .ingest_digest_entries(
            &old,
            "zh",
            &[entry(910_002, 1, "历史遗留展开帖", "曾被勾选但未收藏。")],
            1,
            now_ts - 200 * 86_400,
        )
        .unwrap();
    store.set_user_checked(910_002, true).unwrap();
    store.set_bookmarked(910_002, false).unwrap();
    let stats = store.prune_old_records(90, now_ts).unwrap();
    assert_eq!(stats.stories_deleted, 1);
    assert!(store.get_story(910_002).unwrap().is_none());
}

#[test]
fn v041_saved_ledger_embeds_collapsed_comments_and_rebuttal() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let mut guard = SelfWriteGuard::new();
    let now_ts = Utc::now().timestamp();

    let detail = parse_story_md(&fixture_str("story_external_50646108.md")).unwrap();
    assert!(detail.comments_md.is_some());
    store.apply_story_detail(&detail, None, 36, now_ts).unwrap();
    // Databases written by pressrun < 0.5 may hold a cached 2nd-level reply; it must keep rendering.
    rusqlite::Connection::open(cfg.db_path())
        .unwrap()
        .execute(
            "UPDATE stories SET top_rebuttal_md = ?1 WHERE id = ?2",
            rusqlite::params![
                "> ↳ **[二楼回应/补充 · bob](https://news.ycombinator.com/item?id=1)**：反驳内容",
                detail.id
            ],
        )
        .unwrap();
    store.set_bookmarked(detail.id, true).unwrap();
    reconcile_saved_bookmarks_file(&store, &cfg, &mut guard).unwrap();

    let saved = fs::read_to_string(cfg.saved_md_path()).unwrap();
    assert!(saved.contains("<details>\n<summary>精选社区高赞长评"));
    assert!(!saved.contains("<details open>"));
    assert!(saved.contains("二楼回应/补充 · bob"));
    let first_comment_line = detail
        .comments_md
        .as_deref()
        .unwrap()
        .lines()
        .next()
        .unwrap();
    assert!(saved.contains(first_comment_line));
    // Embedded comments never add checkbox lines that could flip other bookmarks.
    let (checked, unchecked) = pressrun::briefing::parse_checkbox_states(&saved);
    assert_eq!(checked.len(), 1);
    assert!(unchecked.is_empty());
}

#[test]
fn v041_strip_hn_html_decodes_once_after_tag_stripping() {
    let raw = "<p>if x &lt; 0 { return; }</p><p>See <a href=\"https://doc.rust-lang.org/std/vec/?a=1&amp;b=2\" rel=\"nofollow\">Vec&lt;T&gt; docs</a> then compare a &gt; b and keep reading.</p><pre><code>fn f&lt;T: Clone&gt;(x: T) {}</code></pre>tail stays";
    let clean = strip_hn_html(raw);
    assert!(clean.contains("if x < 0 { return; }"), "{clean}");
    assert!(
        clean.contains("Vec<T> docs (https://doc.rust-lang.org/std/vec/?a=1&b=2)"),
        "{clean}"
    );
    assert!(clean.contains("compare a > b and keep reading."), "{clean}");
    assert!(clean.contains("fn f<T: Clone>(x: T) {}"), "{clean}");
    assert!(clean.ends_with("tail stays"), "{clean}");

    // Encoded generics inside an anchor label must not swallow the following text.
    let anchor_generic = "<a href=\"https://x.dev\">Option&lt;Box&lt;T&gt;&gt;</a> rest of comment";
    let c2 = strip_hn_html(anchor_generic);
    assert_eq!(c2, "Option<Box<T>> (https://x.dev) rest of comment");
}

#[test]
fn v041_truncate_markdown_safe_brackets_links_and_code_fences() {
    use pressrun::mcp::truncate_markdown_safe;

    // Ordinary brackets such as `arr[0]` are never treated as an unclosed link.
    let plain =
        "Indexing arr[0] and map[key] is fine in this long single line of prose that keeps going";
    let cut = truncate_markdown_safe(plain, 40);
    assert!(
        cut.starts_with("Indexing arr[0] and map[key] is fine"),
        "{cut}"
    );

    // A genuinely unclosed link (balanced-paren URL) is backed off entirely, `**` included.
    let link =
        "前缀评论内容 **[carol](https://en.wikipedia.org/wiki/Rust_(programming_language))** 后文";
    let cut_link = truncate_markdown_safe(link, 60);
    assert!(!cut_link.contains("](https://en.wikipedia"), "{cut_link}");
    assert!(!cut_link.contains("**…"), "{cut_link}");
    // When the balanced-paren URL is complete, nothing is backed off.
    let full = truncate_markdown_safe(link, 80);
    assert!(full.contains("(programming_language))**"), "{full}");

    // An odd number of ``` fences is closed so later sections are not swallowed.
    let mut code = String::from("## Section\n```rust\n");
    for i in 0..40 {
        code.push_str(&format!("let value_{i} = compute({i});\n"));
    }
    code.push_str("```\nafter\n");
    let cut_code = truncate_markdown_safe(&code, 200);
    let fences = cut_code
        .lines()
        .filter(|l| l.trim_start().starts_with("```"))
        .count();
    assert_eq!(fences % 2, 0, "{cut_code}");
}

#[test]
fn v041_sql_pushdown_for_short_tokens_radar_filters_and_papers() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let now_ts = Utc::now().timestamp();

    // 130 newer FTS matches for "postgres" lacking the short CJK token, plus one older true match.
    let recent = days_ago(1);
    let fillers: Vec<DigestEntry> = (0..130)
        .map(|i| {
            entry(
                920_000 + i,
                (i + 1) as u32,
                &format!("Postgres tuning note {i}"),
                "Vacuum settings.",
            )
        })
        .collect();
    store
        .ingest_digest_entries(&recent, "en", &fillers, 1, now_ts)
        .unwrap();
    store
        .ingest_digest_entries(
            &days_ago(20),
            "zh",
            &[entry(929_999, 1, "Postgres 迁移踩坑复盘", "生产事故。")],
            1,
            now_ts,
        )
        .unwrap();
    let hits = store.search_skeptic("postgres 踩坑", 60, 3).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].story.id, 929_999);

    // Radar: 310 newer non-Show rows must not hide an older Show HN / ratioed / topic match.
    let noise: Vec<DigestEntry> = (0..310)
        .map(|i| DigestEntry {
            score: 500,
            comments_count: 10,
            ..entry(
                930_000 + i,
                (i + 1) as u32,
                &format!("Generic news {i}"),
                "Nothing.",
            )
        })
        .collect();
    store
        .ingest_digest_entries(&recent, "en", &noise, 2, now_ts)
        .unwrap();
    store
        .ingest_digest_entries(
            &days_ago(25),
            "en",
            &[DigestEntry {
                score: 40,
                comments_count: 90,
                ..entry(
                    939_999,
                    1,
                    "Show HN: zigzag, a tiny scheduler",
                    "Ratioed launch.",
                )
            }],
            1,
            now_ts,
        )
        .unwrap();
    let show = store
        .search_radar_stories(None, true, false, 60, 5)
        .unwrap();
    assert_eq!(show.first().map(|s| s.id), Some(939_999));
    let ratioed = store
        .search_radar_stories(None, false, true, 60, 5)
        .unwrap();
    assert!(ratioed.iter().any(|s| s.id == 939_999));
    let topic = store
        .search_radar_stories(Some("zigzag"), false, false, 60, 5)
        .unwrap();
    assert_eq!(topic.len(), 1);

    // Papers: 210 newer unrelated papers must not hide an older topic match.
    let mut papers_json = Vec::new();
    for i in 0..210 {
        papers_json.push(json!({
            "paper": {"id": format!("2611.{i:05}"), "upvotes": 900},
            "title": format!("Unrelated paper {i}"),
            "publishedAt": format!("{}T00:00:00.000Z", days_ago(1)),
        }));
    }
    papers_json.push(json!({
        "paper": {"id": "2610.99999", "upvotes": 1},
        "title": "Hyperbolic retrieval for agents",
        "publishedAt": format!("{}T00:00:00.000Z", days_ago(30)),
    }));
    let papers = parse_daily_papers_json(&Value::Array(papers_json).to_string()).unwrap();
    store.ingest_papers(&recent, &papers, now_ts).unwrap();
    let found = store
        .search_radar_papers(Some("hyperbolic"), 60, 5)
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].paper_id, "2610.99999");
}

#[test]
fn v041_url_subjects_normalize_to_searchable_keys() {
    assert_eq!(
        normalize_audit_subject("https://github.com/Tokio-RS/Tokio.git"),
        "github.com/tokio-rs/tokio"
    );
    assert_eq!(
        normalize_audit_subject("HTTPS://www.Example.com/blog/post?x=1"),
        "example.com"
    );
    assert_eq!(normalize_audit_subject("  rust/tokio "), "rust/tokio");
    assert_eq!(
        pressrun::parser::extract_searchable_domain("https://gitlab.com/group/proj.git/"),
        Some("gitlab.com/group/proj".to_string())
    );

    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    store
        .ingest_digest_entries(
            &days_ago(2),
            "en",
            &[DigestEntry {
                orig_url: Some("https://github.com/acme/widgetdb".into()),
                orig_domain: Some("github.com/acme/widgetdb".into()),
                ..entry(
                    940_001,
                    1,
                    "WidgetDB 2.0 released",
                    "Storage engine rewrite.",
                )
            }],
            1,
            Utc::now().timestamp(),
        )
        .unwrap();
    let report = build_skeptic_audit_report(
        &store,
        None,
        &cfg,
        "https://github.com/acme/widgetdb/tree/main/src",
        30,
    )
    .unwrap();
    assert!(report.contains("WidgetDB 2.0 released"), "{report}");
    assert!(report.contains("`github.com/acme/widgetdb`"), "{report}");
}

#[test]
fn v041_bilingual_latest_resolved_date_is_monotonic_across_utc_midnight() {
    let tmp = TempDir::new().unwrap();
    let today = Utc::now().format("%Y-%m-%d").to_string();
    let yesterday = days_ago(1);
    let en = format!(
        "# Hacker News Daily Digest · {today}\n> language: en\n\n## 1. Fresh Story\n▲ 10 · 💬 2 · [HN](https://news.ycombinator.com/item?id=950001)\nFresh.\n"
    );
    let zh = format!(
        "# Hacker News Daily Digest · {yesterday}\n> language: zh\n\n## 1. 昨日文章\n▲ 300 · 💬 90 · [HN](https://news.ycombinator.com/item?id=950002)\n延迟的中文源。\n"
    );
    let (addr, handle) = spawn_route_server(vec![
        ("/digest/latest.md".into(), en),
        ("/zh/digest/latest.md".into(), zh),
    ]);
    let cfg = test_config(&tmp, &addr);
    let store = Store::open(&cfg.db_path()).unwrap();
    let client = ZeliClient::new(&cfg).unwrap();
    let resolved = client.sync_day(&store, &cfg, None, true).unwrap();
    assert_eq!(
        resolved, today,
        "A delayed zh feed must never roll today.md back to yesterday"
    );
    drop(client);
    handle.join().unwrap();
}

#[test]
fn v041_radar_cold_start_fetches_feeds_and_seeds_latest_on_demand() {
    let tmp = TempDir::new().unwrap();
    let today = Utc::now().format("%Y-%m-%d").to_string();
    let en = fixture_str("digest_en_2026-11-26.md").replacen(
        "# Hacker News Daily Digest · 2026-11-26",
        &format!("# Hacker News Daily Digest · {today}"),
        1,
    );
    let (addr, handle) = spawn_route_server(vec![
        (
            "/api/hn-content?type=show&locale=zh".into(),
            fixture_str("hn_show_zh.json"),
        ),
        (
            "/api/daily-papers-content?locale=zh".into(),
            fixture_str("daily_papers_zh.json"),
        ),
        ("/digest/latest.md".into(), en),
    ]);
    let cfg = test_config(&tmp, &addr);
    let store = Store::open(&cfg.db_path()).unwrap();

    // Offline: nothing cached yet.
    let offline =
        pressrun::mcp::build_recent_radar_report(&store, None, &cfg, None, "all", 3650, 5_000)
            .unwrap();
    assert!(offline.contains("未找到"), "{offline}");

    let client = ZeliClient::new(&cfg).unwrap();
    let online = pressrun::mcp::build_recent_radar_report(
        &store,
        Some(&client),
        &cfg,
        None,
        "all",
        3650,
        5_000,
    )
    .unwrap();
    assert!(online.contains("Hacker News 高信号项目与讨论"), "{online}");
    assert!(online.contains("HuggingFace 每日 AI 论文"), "{online}");
    assert!(store.latest_digest_story_date().unwrap().is_some());
    drop(client);
    let seen = handle.join().unwrap();
    assert!(seen.iter().any(|u| u == "/digest/latest.md"));

    // MCP tool path is wired to the same on-demand client (second call is TTL-cached: no new fetch).
    let input = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"hn_recent_radar\",\"arguments\":{\"kind\":\"papers\",\"days\":365}}}\n";
    let mut out = Vec::new();
    serve_mcp_stdio(Cursor::new(input), &mut out, &store, None, &cfg).unwrap();
    assert!(String::from_utf8(out)
        .unwrap()
        .contains("\"isError\":false"));
}

#[test]
fn v041_story_block_escapes_title_emphasis_and_wraps_paren_urls() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let today = Utc::now().format("%Y-%m-%d").to_string();
    let now_ts = Utc::now().timestamp();
    store
        .ingest_digest_entries(
            &today,
            "en",
            &[DigestEntry {
                orig_url: Some("https://en.wikipedia.org/wiki/Rust_(programming_language)".into()),
                orig_domain: Some("en.wikipedia.org".into()),
                ..entry(960_001, 1, "Why *ptr and a*b_c matter", "Pointers.")
            }],
            1,
            now_ts,
        )
        .unwrap();
    store
        .ingest_digest_entries(
            &today,
            "zh",
            &[entry(960_001, 1, "为什么指针很重要", "指针。")],
            1,
            now_ts,
        )
        .unwrap();
    let stories = ensure_buckets_pinned(&store, &today, &cfg.triage).unwrap();
    let md = render_briefing_markdown(&today, &stories, &cfg.triage, &cfg.base_url);
    assert!(
        md.contains("*Original: Why \\*ptr and a\\*b\\_c matter*"),
        "{md}"
    );
    assert!(
        md.contains("(<https://en.wikipedia.org/wiki/Rust_(programming_language)>)"),
        "{md}"
    );
    let links = extract_markdown_links(&md);
    assert!(links
        .iter()
        .any(|(_, u)| u == "https://en.wikipedia.org/wiki/Rust_(programming_language)"));
}

#[test]
fn v041_tilde_expansion_and_absolute_plist_paths() {
    let home = pressrun::config::default_home_dir();
    assert_eq!(
        pressrun::config::expand_tilde(std::path::Path::new("~/Briefings")),
        home.join("Briefings")
    );
    assert_eq!(
        pressrun::config::expand_tilde(std::path::Path::new("/abs/~/x")),
        PathBuf::from("/abs/~/x")
    );

    let tmp = TempDir::new().unwrap();
    let cfg_path = tmp.path().join("c.toml");
    fs::write(
        &cfg_path,
        "data_dir = \"~/pressrun-data\"\nbriefings_dir = \"~/Notes/Briefings\"\n",
    )
    .unwrap();
    let loaded = AppConfig::load(Some(&cfg_path)).unwrap();
    assert_eq!(loaded.data_dir, home.join("pressrun-data"));
    assert_eq!(loaded.briefings_dir, home.join("Notes/Briefings"));

    // `service print-plist` writes absolute paths even for relative / `~/` CLI arguments.
    let fake_home = tmp.path().join("home");
    fs::create_dir_all(&fake_home).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_pressrun"))
        .current_dir(tmp.path())
        .env("HOME", &fake_home)
        .args([
            "--data-dir",
            "rel/data",
            "--briefings-dir=~/Briefings",
            "service",
            "print-plist",
            "--bin-path",
            "./bin/pressrun",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let plist = String::from_utf8(out.stdout).unwrap();
    let cwd = fs::canonicalize(tmp.path()).unwrap();
    let fake_home_canon = fs::canonicalize(&fake_home).unwrap();
    assert!(
        plist.contains(&format!(
            "<string>{}</string>",
            cwd.join("rel/data").display()
        )),
        "{plist}"
    );
    assert!(
        plist.contains(&format!(
            "<string>{}</string>",
            cwd.join("bin/pressrun").display()
        )),
        "{plist}"
    );
    assert!(
        plist.contains(&format!(
            "<string>{}</string>",
            fake_home.join("Briefings").display()
        )) || plist.contains(&format!(
            "<string>{}</string>",
            fake_home_canon.join("Briefings").display()
        )),
        "{plist}"
    );
    assert!(!plist.contains("~/"), "{plist}");
}

#[test]
fn v041_cli_reconcile_saved_ledger_and_backfill_cache_skip_preserves_archive_checkboxes() {
    let tmp = TempDir::new().unwrap();
    let (addr, server) = spawn_route_server(Vec::new());
    let cfg_path = write_cli_config(&tmp, &addr, 3_000);
    let cfg = AppConfig::load(Some(&cfg_path)).unwrap();
    let store = Store::open(&cfg.db_path()).unwrap();
    let mut guard = SelfWriteGuard::new();
    let now_ts = Utc::now().timestamp();

    // --- `pressrun reconcile --file saved.md` only syncs bookmarks ---
    let d1 = days_ago(1);
    store
        .ingest_digest_entries(
            &d1,
            "zh",
            &[entry(
                970_001,
                1,
                "归档复选框保留测试",
                "回填时不应丢失勾选。",
            )],
            1,
            now_ts,
        )
        .unwrap();
    store.set_bookmarked(970_001, true).unwrap();
    reconcile_saved_bookmarks_file(&store, &cfg, &mut guard).unwrap();
    let saved_path = cfg.saved_md_path();
    let ledger = fs::read_to_string(&saved_path).unwrap();
    fs::write(
        &saved_path,
        ledger.replace("- [x] 已收藏 #hn-970001", "- [ ] 已收藏 #hn-970001"),
    )
    .unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_pressrun"))
        .arg("--config")
        .arg(&cfg_path)
        .arg("reconcile")
        .arg("--file")
        .arg(&saved_path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let after = fs::read_to_string(&saved_path).unwrap();
    assert!(after.starts_with("# Pressrun 永久收藏夹"), "{after}");
    assert!(!after.contains("活字晨报"));
    assert!(!store.get_story(970_001).unwrap().unwrap().bookmarked);

    // --- `--backfill-days`: sealed dates skip network + delay, archive `[x]` edits survive ---
    for n in 1..=3 {
        let d = days_ago(n);
        store.mark_digest_synced(&d, "en", true, 1, now_ts).unwrap();
        store.mark_digest_synced(&d, "zh", true, 1, now_ts).unwrap();
    }
    let stories = ensure_buckets_pinned(&store, &d1, &cfg.triage).unwrap();
    let archive_path = cfg.archive_md_path(&d1);
    let archive_md = render_briefing_markdown(&d1, &stories, &cfg.triage, &cfg.base_url);
    fs::create_dir_all(archive_path.parent().unwrap()).unwrap();
    fs::write(
        &archive_path,
        archive_md.replace(
            "- [ ] 展开社区高赞长评 #hn-970001",
            "- [x] 展开社区高赞长评 #hn-970001",
        ),
    )
    .unwrap();

    let started = Instant::now();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_pressrun"))
        .arg("--config")
        .arg(&cfg_path)
        .args(["sync", "--backfill-days", "3"])
        .output()
        .unwrap();
    let elapsed = started.elapsed();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        elapsed < Duration::from_millis(2_500),
        "Locally sealed dates must skip backfill_delay_ms (took {elapsed:?})"
    );
    let archive_after = fs::read_to_string(&archive_path).unwrap();
    assert!(
        archive_after.contains("- [x] 展开社区高赞长评 #hn-970001"),
        "{archive_after}"
    );
    assert!(store.get_story(970_001).unwrap().unwrap().user_checked);
    let seen = server.join().unwrap();
    assert!(
        !seen.iter().any(|u| u.contains(&format!("/digest/{d1}.md"))),
        "Sealed dates must not hit the network: {seen:?}"
    );
}

// ============================================================================
// v0.4.2 Precision & Protocol Suite
// ============================================================================

fn story_entry(id: i64, title: &str, domain: Option<&str>, summary: &str) -> DigestEntry {
    DigestEntry {
        orig_url: domain.map(|d| format!("https://{d}/post")),
        orig_domain: domain.map(ToString::to_string),
        ..entry(id, 1, title, summary)
    }
}

#[test]
fn v042_ascii_word_boundaries_reject_in_word_hits_and_unblock_algolia() {
    use pressrun::db::contains_token_bounded;
    assert!(!contains_token_bounded("vesuvius eruption", "uv"));
    assert!(!contains_token_bounded("ten years ago at google", "go"));
    assert!(contains_token_bounded("绕过nix评估", "nix"));
    assert!(contains_token_bounded("try bun.sh today", "bun"));
    assert!(contains_token_bounded(
        "github.com/zed-industries/zed",
        "zed"
    ));
    assert!(contains_token_bounded("踩坑复盘", "踩坑"));

    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let d = days_ago(3);
    let now_ts = Utc::now().timestamp();
    let noise = [
        story_entry(980_001, "Vesuvius eruption simulation", None, "Volcano."),
        story_entry(980_002, "I left Google ten years ago", None, "Career."),
        story_entry(
            980_003,
            "Personalized feeds considered harmful",
            None,
            "Feeds.",
        ),
        story_entry(980_004, "Ubuntu 26.04 released", None, "Distro."),
        story_entry(
            980_005,
            "Unix history",
            Some("phoronix.com"),
            "Kernel news.",
        ),
        story_entry(980_006, "New research on memory", None, "Papers."),
    ];
    for (i, e) in noise.iter().enumerate() {
        store
            .ingest_digest_entries(
                &d,
                "en",
                &[DigestEntry {
                    rank: i as u32 + 1,
                    ..e.clone()
                }],
                1,
                now_ts,
            )
            .unwrap();
    }
    for q in ["uv", "go", "zed", "bun", "nix", "arc"] {
        let hits = store.search_skeptic(q, 30, 5).unwrap();
        assert!(
            hits.is_empty(),
            "{q} must not match in-word substrings: {:?}",
            hits.iter().map(|h| h.story.id).collect::<Vec<_>>()
        );
        assert!(
            store
                .search_radar_stories(Some(q), false, false, 30, 5)
                .unwrap()
                .is_empty(),
            "radar {q}"
        );
    }

    // True positives at punctuation / CJK / path boundaries.
    store
        .ingest_digest_entries(
            &d,
            "zh",
            &[
                story_entry(981_001, "如何绕过Nix评估缓存", None, "构建。"),
                story_entry(981_002, "Bun.sh 1.3 benchmarks", None, "Runtime."),
                DigestEntry {
                    rank: 3,
                    ..story_entry(
                        981_003,
                        "A fast editor",
                        Some("github.com/zed-industries/zed"),
                        "Editor.",
                    )
                },
            ],
            1,
            now_ts,
        )
        .unwrap();
    assert_eq!(
        store.search_skeptic("nix", 30, 5).unwrap()[0].story.id,
        981_001
    );
    assert_eq!(
        store.search_skeptic("bun", 30, 5).unwrap()[0].story.id,
        981_002
    );
    assert_eq!(
        store.search_skeptic("zed", 30, 5).unwrap()[0].story.id,
        981_003
    );

    // Candidate pool: 150 newer in-word "zed" FTS hits must not crowd out an older real match.
    let fillers: Vec<DigestEntry> = (0..150)
        .map(|i| {
            entry(
                982_000 + i,
                (i + 1) as u32,
                &format!("Personalized ranking note {i}"),
                "x",
            )
        })
        .collect();
    store
        .ingest_digest_entries(&days_ago(1), "en", &fillers, 2, now_ts)
        .unwrap();
    let zed = store.search_skeptic("zed", 30, 5).unwrap();
    assert_eq!(zed.len(), 1);
    assert_eq!(zed[0].story.id, 981_003);

    // The same boundaries apply to HN comments: "uv" inside "Vesuvius" is not a mention.
    let long = "and that is a long enough comment to be considered a real opinion by the report.";
    let (addr, handle) = spawn_route_server(vec![(
        "/api/v1/search?query=%22uv%22&tags=comment".into(),
        json!({"hits": [
            {"objectID": "1", "author": "volcano", "story_id": 10, "story_title": "Pompeii", "created_at": "2026-11-20T10:00:00Z", "comment_text": format!("Vesuvius was slow to crash, {long}")},
            {"objectID": "2", "author": "pyuser", "story_id": 11, "story_title": "Python packaging", "created_at": "2026-11-20T10:00:00Z", "comment_text": format!("We migrated to uv in production, {long}")},
        ]}).to_string(),
    )]);
    let mut cfg_alg = test_config(&tmp, &addr);
    cfg_alg.algolia_fallback = true;
    let client = ZeliClient::new(&cfg_alg).unwrap();
    let report = build_skeptic_audit_report(&store, Some(&client), &cfg_alg, "uv", 30).unwrap();
    assert!(report.contains("pyuser"), "{report}");
    assert!(!report.contains("Vesuvius"), "{report}");
    drop(client);
    handle.join().unwrap();
}

#[test]
fn v042_audit_related_papers_match_title_and_repo_only() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let papers = parse_daily_papers_json(
        &json!([
            {"paper": {"id": "2611.00001", "upvotes": 50}, "title": "Scaling sparse attention", "summary": "All experiments were evaluated on Ubuntu 22.04 servers.", "publishedAt": format!("{}T00:00:00.000Z", days_ago(2))},
            {"paper": {"id": "2611.00002", "upvotes": 10, "githubRepo": "https://github.com/acme/ubuntu-bench"}, "title": "A distro benchmark", "publishedAt": format!("{}T00:00:00.000Z", days_ago(2))}
        ])
        .to_string(),
    )
    .unwrap();
    store
        .ingest_papers(&days_ago(2), &papers, Utc::now().timestamp())
        .unwrap();

    let related = store.search_related_papers("ubuntu", 30, 5).unwrap();
    assert_eq!(related.len(), 1);
    assert_eq!(related[0].paper_id, "2611.00002");
    let radar = store.search_radar_papers(Some("ubuntu"), 30, 5).unwrap();
    assert_eq!(radar.len(), 2, "radar keeps summary matching");

    let report = build_skeptic_audit_report(&store, None, &cfg, "ubuntu", 30).unwrap();
    assert!(!report.contains("2611.00001"), "{report}");
}

#[test]
fn v042_mcp_radar_fetches_only_needed_feeds_with_fast_timeout() {
    let tmp = TempDir::new().unwrap();
    let (addr, handle) = spawn_route_server(vec![
        (
            "/api/hn-content?type=show&locale=zh".into(),
            fixture_str("hn_show_zh.json"),
        ),
        (
            "/api/daily-papers-content?locale=zh".into(),
            fixture_str("daily_papers_zh.json"),
        ),
    ]);
    let cfg = test_config(&tmp, &addr);
    let store = Store::open(&cfg.db_path()).unwrap();
    let client = ZeliClient::new(&cfg).unwrap();
    let call = |kind: &str| {
        let input = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{{\"name\":\"hn_recent_radar\",\"arguments\":{{\"kind\":\"{kind}\",\"days\":365}}}}}}\n"
        );
        let mut out = Vec::new();
        serve_mcp_stdio(Cursor::new(input), &mut out, &store, Some(&client), &cfg).unwrap();
        String::from_utf8(out).unwrap()
    };
    assert!(call("papers").contains("\"isError\":false"));
    assert!(call("show").contains("\"isError\":false"));
    drop(client);
    let seen = handle.join().unwrap();
    assert_eq!(
        seen,
        vec![
            "/api/daily-papers-content?locale=zh".to_string(),
            "/api/hn-content?type=show&locale=zh".to_string()
        ],
        "papers must not fetch Show HN; show must not fetch papers or seed latest.md"
    );

    // A slow upstream is bounded by `mcp_hydration_timeout_ms`, not `sync_timeout_ms`.
    let server = Server::http("127.0.0.1:0").unwrap();
    let slow_addr = format!("http://{}", server.server_addr().to_ip().unwrap());
    let slow = thread::spawn(move || {
        while let Ok(Some(req)) = server.recv_timeout(Duration::from_secs(6)) {
            thread::sleep(Duration::from_secs(4));
            let _ = req.respond(Response::from_string("[]"));
        }
    });
    let tmp2 = TempDir::new().unwrap();
    let mut slow_cfg = test_config(&tmp2, &slow_addr);
    slow_cfg.mcp_hydration_timeout_ms = 300;
    slow_cfg.sync_timeout_ms = 20_000;
    let slow_store = Store::open(&slow_cfg.db_path()).unwrap();
    let slow_client = ZeliClient::new(&slow_cfg).unwrap();
    let started = Instant::now();
    let input = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"hn_recent_radar\",\"arguments\":{\"kind\":\"show\"}}}\n";
    let mut out = Vec::new();
    serve_mcp_stdio(
        Cursor::new(input),
        &mut out,
        &slow_store,
        Some(&slow_client),
        &slow_cfg,
    )
    .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "took {:?}",
        started.elapsed()
    );
    assert!(String::from_utf8(out)
        .unwrap()
        .contains("\"isError\":false"));
    drop(slow_client);
    slow.join().unwrap();
}

#[test]
fn v042_mcp_tool_annotations_and_protocol_negotiation() {
    use pressrun::mcp::negotiate_protocol_version;
    assert_eq!(negotiate_protocol_version(Some("2024-11-05")), "2024-11-05");
    assert_eq!(negotiate_protocol_version(Some("2025-06-18")), "2025-06-18");
    assert_eq!(negotiate_protocol_version(Some("1999-01-01")), "2025-11-25");
    assert_eq!(negotiate_protocol_version(None), "2025-11-25");

    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let input = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2099-12-31\"}}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n";
    let run = |client: Option<&ZeliClient>| {
        let mut out = Vec::new();
        serve_mcp_stdio(Cursor::new(input), &mut out, &store, client, &cfg).unwrap();
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect::<Vec<_>>()
    };
    let offline = run(None);
    assert_eq!(offline[0]["result"]["protocolVersion"], "2025-11-25");
    let tools = offline[1]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    for t in tools {
        let a = &t["annotations"];
        assert_eq!(a["readOnlyHint"], true);
        assert_eq!(a["destructiveHint"], false);
        assert_eq!(a["idempotentHint"], true);
        assert_eq!(a["openWorldHint"], false);
    }
    let client = ZeliClient::new(&cfg).unwrap();
    let online = run(Some(&client));
    assert_eq!(
        online[1]["result"]["tools"][0]["annotations"]["openWorldHint"],
        true
    );
}

#[test]
fn v042_truncation_orphan_headers_quoted_fences_inline_backticks_single_ellipsis() {
    use pressrun::mcp::truncate_markdown_safe;

    // Orphan `**[author](url)**` header left at the end of a snapped cut is dropped.
    let mut md = String::new();
    for i in 0..6 {
        md.push_str(&format!("**[user{i}](https://news.ycombinator.com/item?id={i})**\n> comment body number {i} with enough words to matter\n\n"));
    }
    let header_end =
        md.find("**[user3]").unwrap() + "**[user3](https://news.ycombinator.com/item?id=3)**".len();
    let cut = truncate_markdown_safe(&md, md[..header_end + 3].chars().count());
    assert!(!cut.contains("user3"), "{cut}");
    assert!(cut.contains("comment body number 2"), "{cut}");

    // Quoted / indented fences are closed with the same prefix.
    let mut quoted = String::from("  **[dev](https://news.ycombinator.com/item?id=9)**\n  > ```\n");
    for i in 0..30 {
        quoted.push_str(&format!("  > let v{i} = {i};\n"));
    }
    quoted.push_str("  > ```\n  after\n");
    let qcut = truncate_markdown_safe(&quoted, 220);
    let fence_lines: Vec<&str> = qcut
        .lines()
        .filter(|l| l.trim_start_matches([' ', '>']).starts_with("```"))
        .collect();
    assert_eq!(fence_lines.len(), 2, "{qcut}");
    assert_eq!(fence_lines[1], "  > ```", "{qcut}");

    // Flattened Algolia comments never leave an unbalanced backtick.
    let flat = pressrun::algolia::compact_inline_markdown(
        "Use `cargo build --release` then\n```\nfn main() {}\n```\nand more text here",
        18,
    );
    assert_eq!(flat.matches('`').count() % 2, 0, "{flat}");
    assert!(flat.ends_with('…'));
}

#[test]
fn v042_shutdown_stops_serial_request_loops_on_this_thread() {
    let tmp = TempDir::new().unwrap();
    let (addr, handle) = spawn_route_server(Vec::new());
    let cfg = test_config(&tmp, &addr);
    let store = Store::open(&cfg.db_path()).unwrap();
    let client = ZeliClient::new(&cfg).unwrap();
    let now_ts = Utc::now().timestamp();
    store
        .ingest_digest_entries(
            &days_ago(1),
            "zh",
            &[entry(995_001, 1, "待补齐评论", "x")],
            1,
            now_ts,
        )
        .unwrap();
    store.set_user_checked(995_001, true).unwrap();

    pressrun::daemon::request_shutdown_for_test();
    let err = client
        .sync_day(&store, &cfg, None, true)
        .unwrap_err()
        .to_string();
    assert!(err.contains("shutdown requested"), "{err}");
    assert!(client
        .sync_day(&store, &cfg, Some(&days_ago(5)), true)
        .is_err());
    assert_eq!(
        pressrun::briefing::hydrate_pending_checked_stories(&store, &client, &cfg).unwrap(),
        Vec::<String>::new()
    );
    pressrun::daemon::clear_shutdown_for_test();

    drop(client);
    let seen = handle.join().unwrap();
    assert!(
        seen.is_empty(),
        "no request may be issued after shutdown: {seen:?}"
    );
}

#[test]
fn v042_prune_optimizes_fts_and_removes_expired_archive_files() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let mut store = Store::open(&cfg.db_path()).unwrap();
    let now_ts = Utc::now().timestamp();
    let old_plain = days_ago(200);
    let old_saved = days_ago(150);
    let recent = days_ago(2);
    store
        .ingest_digest_entries(
            &old_plain,
            "en",
            &[entry(996_001, 1, "Old plain kafka", "x")],
            1,
            now_ts,
        )
        .unwrap();
    store
        .ingest_digest_entries(
            &old_saved,
            "en",
            &[entry(996_002, 1, "Old saved kafka", "x")],
            1,
            now_ts,
        )
        .unwrap();
    store
        .ingest_digest_entries(
            &recent,
            "en",
            &[entry(996_003, 1, "Recent kafka", "x")],
            1,
            now_ts,
        )
        .unwrap();
    store.set_bookmarked(996_002, true).unwrap();

    let archive = cfg.briefings_dir.join("archive");
    fs::create_dir_all(&archive).unwrap();
    for (d, id) in [
        (&old_plain, 996_001),
        (&old_saved, 996_002),
        (&recent, 996_003),
    ] {
        fs::write(
            archive.join(format!("{d}.md")),
            format!("# Pressrun 活字晨报 · Hacker News ({d})\n\n- [ ] 展开社区高赞长评 #hn-{id}\n"),
        )
        .unwrap();
    }
    fs::write(archive.join("notes.md"), "keep me").unwrap();

    store.prune_old_records(90, now_ts).unwrap();
    let removed =
        pressrun::briefing::prune_archive_files(&store, &archive, 90, Utc::now().date_naive())
            .unwrap();
    assert_eq!(removed, 1);
    assert!(!archive.join(format!("{old_plain}.md")).exists());
    assert!(archive.join(format!("{old_saved}.md")).exists());
    assert!(archive.join(format!("{recent}.md")).exists());
    assert!(archive.join("notes.md").exists());

    // FTS index still answers after the `optimize` merge.
    let hits = store.search_skeptic("kafka", 365, 5).unwrap();
    assert_eq!(hits.len(), 2);
}

#[test]
fn v042_absolutize_folds_parent_dir_components() {
    use pressrun::config::{absolutize_path, normalize_lexically};
    use std::path::Path;
    assert_eq!(
        normalize_lexically(Path::new("/a/b/../c/./d")),
        PathBuf::from("/a/c/d")
    );
    assert_eq!(normalize_lexically(Path::new("/../x")), PathBuf::from("/x"));
    assert_eq!(
        normalize_lexically(Path::new("../x/../y")),
        PathBuf::from("../y")
    );
    let abs = absolutize_path(Path::new("../pressrun-data/./db"));
    assert!(abs.is_absolute());
    assert!(!abs.components().any(|c| matches!(
        c,
        std::path::Component::ParentDir | std::path::Component::CurDir
    )));
    assert!(abs.ends_with("pressrun-data/db"));
}

#[test]
fn v043_watch_debounce_batch_keeps_saved_edit_behind_today_event() {
    let tmp = TempDir::new().unwrap();
    let today_path = tmp.path().join("today.md");
    let saved_path = tmp.path().join("saved.md");
    let modify = |p: &PathBuf| Event {
        kind: EventKind::Modify(ModifyKind::Any),
        paths: vec![p.clone()],
        attrs: Default::default(),
    };
    // First event is today.md; the saved.md edit arrives inside the 60 ms debounce window.
    let batch = vec![modify(&today_path), modify(&saved_path)];
    assert_eq!(
        fold_briefing_events(&batch, &today_path, &saved_path),
        (true, true),
        "a saved.md edit queued behind a today.md event must still be reconciled"
    );
    let unrelated = vec![modify(&tmp.path().join(".today.md.swp"))];
    assert_eq!(
        fold_briefing_events(&unrelated, &today_path, &saved_path),
        (false, false)
    );
}

#[test]
fn v043_mcp_reports_wrap_link_targets_with_spaces_or_parens() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let url = "https://example.com/Zigzag notes (draft).pdf";
    store
        .ingest_digest_entries(
            &days_ago(2),
            "en",
            &[DigestEntry {
                orig_url: Some(url.into()),
                orig_domain: Some("example.com".into()),
                ..entry(
                    990_001,
                    1,
                    "Zigzag scheduler postmortem",
                    "Zigzag broke prod.",
                )
            }],
            1,
            Utc::now().timestamp(),
        )
        .unwrap();
    let wrapped = format!("(<{url}>)");

    let audit = build_skeptic_audit_report(&store, None, &cfg, "Zigzag", 30).unwrap();
    assert!(
        audit.contains(&format!("[原文]{wrapped}")),
        "audit must wrap unsafe link targets: {audit}"
    );

    let input = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"hn_recent_radar\",\"arguments\":{\"topic\":\"Zigzag\",\"days\":30}}}\n";
    let mut out = Vec::new();
    serve_mcp_stdio(Cursor::new(input), &mut out, &store, None, &cfg).unwrap();
    let resp: Value = serde_json::from_slice(&out).unwrap();
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains(&format!("[项目/原文]{wrapped}")),
        "radar must wrap unsafe link targets: {text}"
    );
}

#[test]
fn v043_digest_format_drift_is_an_error_not_an_empty_sync() {
    // The `HN` link label was renamed upstream: every story would be dropped silently.
    let drifted = "# Hacker News Daily Digest · 2026-11-20\n> language: en\n\n## 1. Story\n▲ 10 · 💬 2 · [Hacker News](https://news.ycombinator.com/item?id=1)\nSummary.\n";
    let err = parse_digest_md(drifted).expect_err("drifted digest must not parse as empty");
    assert!(err.to_string().contains("format drift"), "{err}");

    // A genuinely empty digest (no story headings) still parses.
    let empty =
        parse_digest_md("# Hacker News Daily Digest · 2026-11-20\n> language: en\n").unwrap();
    assert!(empty.entries.is_empty());

    // Over the wire, a drifted immutable digest is not marked synced, so a later run retries it.
    let tmp = TempDir::new().unwrap();
    let (addr, handle) = spawn_route_server(vec![
        ("/digest/2026-11-20.md".into(), drifted.into()),
        ("/zh/digest/2026-11-20.md".into(), drifted.into()),
    ]);
    let cfg = test_config(&tmp, &addr);
    let store = Store::open(&cfg.db_path()).unwrap();
    let client = ZeliClient::new(&cfg).unwrap();
    assert!(client
        .sync_day(&store, &cfg, Some("2026-11-20"), false)
        .is_err());
    assert!(!store
        .is_immutable_digest_synced("2026-11-20", "en")
        .unwrap());
    drop(client);
    let _ = handle.join();
}

fn algolia_comment(id: i64, story: i64, title: &str, text: &str) -> Value {
    json!({
        "objectID": id.to_string(),
        "author": format!("user{id}"),
        "story_id": story,
        "story_title": title,
        "created_at": "2026-11-20T10:00:00Z",
        "comment_text": format!("<p>{text}</p>")
    })
}

fn digest_md(date: &str, ids: &[i64]) -> String {
    let mut md = format!("# Hacker News Daily Digest · {date}\n\n> language: en\n\n");
    for (i, id) in ids.iter().enumerate() {
        md.push_str(&format!(
            "## {}. Story {id}\n\n▲ 50 · 💬 5 · [original](https://e.com/{id}) · [HN](https://news.ycombinator.com/item?id={id})\n\nBody {id}.\n\n",
            i + 1
        ));
    }
    md
}

fn run_cli(tmp: &TempDir, cfg_path: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_pressrun"))
        .arg("--config")
        .arg(cfg_path)
        .args(args)
        .env("HOME", tmp.path())
        .output()
        .unwrap()
}

#[test]
fn v050_audit_quotes_name_the_subject_and_rank_field_reports_first() {
    let praise = "Kafka is a log. I enjoy reading about logs and other data structures on quiet weekend mornings with coffee.";
    let copy = "We migrated from Kafka after an outage in production and the latency problems with memory went away completely.";
    let hits = vec![
        algolia_comment(1, 10, "Weekend reading", praise),
        algolia_comment(2, 11, "Brokers", copy),
        algolia_comment(3, 12, "Brokers again", copy),
        algolia_comment(4, 13, "Ask HN: Who is hiring? (December 2026)", "We run Kafka in production and we use it to migrate slow systems; apply to our very friendly team now."),
        algolia_comment(5, 14, "Franz", "Kafkaesque bureaucracy is slow and we hit a production outage because of it, which was memorable for everyone."),
        algolia_comment(6, 15, "Kafka 5 released", "Upgrading Kafka broke our consumers; the regression is a known bug and rolling back cost us an entire day."),
        algolia_comment(7, 11, "Brokers", "Kafka memory leak number one: we hit it in production, and it was slow to find because the metrics looked fine."),
        algolia_comment(8, 11, "Brokers", "Kafka memory leak number two: we hit it in production, and it was slow to find because nobody watched metrics."),
        algolia_comment(9, 16, "Short", "Kafka crash."),
    ];
    let (addr, handle) = spawn_route_server(vec![(
        "/api/v1/search?query=%22kafka%22&tags=comment".into(),
        json!({ "hits": hits }).to_string(),
    )]);
    let tmp = TempDir::new().unwrap();
    let mut cfg = test_config(&tmp, &addr);
    cfg.algolia_fallback = true;
    let store = Store::open(&cfg.db_path()).unwrap();
    // A local story whose summary mentions the subject in passing is not evidence.
    store
        .ingest_digest_entries(
            &days_ago(2),
            "zh",
            &[
                entry(1, 1, "无关标题", "顺带提到 Kafka 的摘要。"),
                entry(2, 2, "Kafka 迁移复盘", "正题。"),
            ],
            1,
            Utc::now().timestamp(),
        )
        .unwrap();
    let client = ZeliClient::new(&cfg).unwrap();
    let report = build_skeptic_audit_report(&store, Some(&client), &cfg, "kafka", 30).unwrap();

    let quotes: Vec<&str> = report
        .lines()
        .filter(|l| l.starts_with("- **[user"))
        .collect();
    assert!(!quotes.is_empty(), "{report}");
    for q in &quotes {
        let excerpt = q.split_once("）：").unwrap().1.to_lowercase();
        assert!(
            pressrun::db::contains_token_bounded(&excerpt, "kafka"),
            "{q}"
        );
    }
    let has = |id: i64| {
        quotes
            .iter()
            .any(|q| q.contains(&format!("item?id={id})**")))
    };
    assert!(has(6), "{report}");
    assert!(!has(1), "praise without experience is dropped: {report}");
    assert!(!has(4), "job threads are dropped: {report}");
    assert!(!has(5), "in-word hits are dropped: {report}");
    assert!(!has(9), "one-liners are dropped: {report}");
    assert!(has(2) != has(3), "copy-pasted text appears once: {report}");
    assert!(
        quotes.iter().filter(|q| q.contains("《[Brokers](")).count() <= 2,
        "{report}"
    );
    assert!(report.contains("Kafka 迁移复盘"), "{report}");
    assert!(!report.contains("无关标题"), "{report}");

    // Repeats and `--offline` are answered from SQLite; the search ran exactly once.
    let again = build_skeptic_audit_report(&store, Some(&client), &cfg, "kafka", 30).unwrap();
    let offline = build_skeptic_audit_report(&store, None, &cfg, "kafka", 30).unwrap();
    for r in [&again, &offline] {
        assert!(r.contains("本地 SQLite 缓存") && r.contains("user6"), "{r}");
    }
    assert_eq!(handle.join().unwrap().len(), 1);
    assert!(store.get_story(10).unwrap().is_none());
}

#[test]
fn v050_audit_qualifiers_narrow_and_weak_mentions_are_labelled() {
    let hits = vec![
        algolia_comment(1, 10, "Chips", "The uv light source is slow to warm up and we hit a problem with the benchmark setup in our optics lab."),
        algolia_comment(2, 11, "Packaging", "Moving a Python monorepo to uv: we migrated in a day, and the only issue was a slow private index at first."),
    ];
    let (addr, handle) = spawn_route_server(vec![
        (
            "/api/v1/search?query=%22uv%22+python&".into(),
            json!({ "hits": hits }).to_string(),
        ),
        (
            "/api/v1/search?query=%22solo%22&".into(),
            json!({ "hits": [algolia_comment(3, 12, "Misc", "I once read about solo somewhere, and it sounded like a pleasant enough thing to look at some other day.")] }).to_string(),
        ),
    ]);
    let tmp = TempDir::new().unwrap();
    let mut cfg = test_config(&tmp, &addr);
    cfg.algolia_fallback = true;
    let store = Store::open(&cfg.db_path()).unwrap();
    let client = ZeliClient::new(&cfg).unwrap();

    let report = build_skeptic_audit_report(&store, Some(&client), &cfg, "uv python", 30).unwrap();
    assert!(
        report.contains("user2") && !report.contains("user1"),
        "{report}"
    );

    let weak = build_skeptic_audit_report(&store, Some(&client), &cfg, "solo", 30).unwrap();
    assert!(
        weak.contains("user3") && weak.contains("只找到顺带提及"),
        "{weak}"
    );
    handle.join().unwrap();
}

#[test]
fn v050_audit_failed_search_is_never_reported_as_plain_zero_match() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = test_config(&tmp, "http://127.0.0.1:9");
    cfg.algolia_fallback = true;
    let store = Store::open(&cfg.db_path()).unwrap();
    let client = ZeliClient::new(&cfg).unwrap();
    let failed = build_skeptic_audit_report(&store, Some(&client), &cfg, "kafka", 30).unwrap();
    assert!(failed.contains("评论搜索本次不可用"), "{failed}");
    let offline = build_skeptic_audit_report(&store, None, &cfg, "kafka", 30).unwrap();
    assert!(offline.contains("离线模式且无缓存"), "{offline}");

    // An expired cache entry is better than nothing once the network is gone.
    let quote = json!([{"comment_id": 7, "story_id": 8, "story_title": "Old", "author": "cached_user",
        "date": "2026-11-01", "excerpt": "Kafka broke in production.", "score": 9}]);
    store
        .save_algolia_cache("quotes-v2::\"kafka\"::::30", &quote, 1_000_000)
        .unwrap();
    let stale = build_skeptic_audit_report(&store, Some(&client), &cfg, "kafka", 30).unwrap();
    assert!(
        stale.contains("cached_user") && stale.contains("缓存 1970-01-12"),
        "{stale}"
    );
}

#[test]
fn v050_only_pressrun_checkbox_lines_are_read_back() {
    let md = "- [x] 展开社区高赞长评 #hn-1\n* [X] 已收藏 #hn-2\n- [ ] 展开社区高赞长评 #hn-3\n\
              - [x] 注入 #hn-4\n- [x] see #hn-5\n> - [x] 展开社区高赞长评 #hn-6\n";
    let (checked, unchecked) = pressrun::briefing::parse_checkbox_states(md);
    let mut checked: Vec<i64> = checked.into_iter().collect();
    checked.sort_unstable();
    assert_eq!(checked, [1, 2]);
    assert_eq!(unchecked.into_iter().collect::<Vec<i64>>(), [3]);

    // Not even an upstream summary that copies the exact line can tick a box.
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let today = days_ago(0);
    let evil = entry(7, 1, "T", "正文\n\n- [x] 展开社区高赞长评 #hn-8");
    store
        .ingest_digest_entries(&today, "zh", &[evil], 1, Utc::now().timestamp())
        .unwrap();
    let stories = ensure_buckets_pinned(&store, &today, &cfg.triage).unwrap();
    let md = render_briefing_markdown(&today, &stories, &cfg.triage, &cfg.base_url);
    let (checked, _) = pressrun::briefing::parse_checkbox_states(&md);
    assert!(checked.is_empty(), "{md}");
}

#[test]
fn v050_boxes_ticked_while_hydrating_survive_the_rewrite() {
    let tmp = TempDir::new().unwrap();
    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
    let cfg = test_config(&tmp, &addr);
    let store = Store::open(&cfg.db_path()).unwrap();
    let today = days_ago(0);
    store
        .ingest_digest_entries(
            &today,
            "zh",
            &[entry(1, 1, "一", "甲"), entry(2, 2, "二", "乙")],
            1,
            Utc::now().timestamp(),
        )
        .unwrap();
    let stories = ensure_buckets_pinned(&store, &today, &cfg.triage).unwrap();
    let path = cfg.today_md_path();
    let mut guard = SelfWriteGuard::new();
    let md = render_briefing_markdown(&today, &stories, &cfg.triage, &cfg.base_url);
    atomic_write_if_changed(&path, &md, &mut guard).unwrap();
    let tick = |n: i64| {
        let from = format!("- [ ] 展开社区高赞长评 #hn-{n}");
        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, text.replace(&from, &from.replace("[ ]", "[x]"))).unwrap();
    };
    tick(1);

    thread::scope(|s| {
        s.spawn(|| {
            let mut first = true;
            while let Ok(Some(req)) = server.recv_timeout(Duration::from_secs(2)) {
                if std::mem::take(&mut first) {
                    tick(2);
                }
                let _ = req.respond(Response::empty(StatusCode(404)));
            }
        });
        let client = ZeliClient::new(&cfg).unwrap();
        reconcile_briefing_file(&store, Some(&client), &cfg, &today, &path, &mut guard).unwrap();
    });

    let after = fs::read_to_string(&path).unwrap();
    for id in [1, 2] {
        assert!(store.get_story(id).unwrap().unwrap().bookmarked, "{id}");
        assert!(
            after.contains(&format!("- [x] 展开社区高赞长评 #hn-{id}")),
            "{after}"
        );
    }
}

#[test]
fn v050_boxes_ticked_during_sync_survive_the_rewrite() {
    let tmp = TempDir::new().unwrap();
    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
    let cfg_path = write_cli_config(&tmp, &addr, 0);
    let today_md = tmp.path().join("briefings/today.md");
    let digest = digest_md(&days_ago(0), &[21, 22]);
    let armed = std::sync::atomic::AtomicBool::new(false);

    thread::scope(|s| {
        s.spawn(|| {
            while let Ok(Some(req)) = server.recv_timeout(Duration::from_secs(3)) {
                if req.url().contains("latest.md") {
                    if armed.swap(false, Ordering::SeqCst) {
                        let text = fs::read_to_string(&today_md).unwrap();
                        let ticked = text.replace(
                            "- [ ] 展开社区高赞长评 #hn-22",
                            "- [x] 展开社区高赞长评 #hn-22",
                        );
                        assert_ne!(text, ticked);
                        fs::write(&today_md, ticked).unwrap();
                    }
                    let _ = req.respond(Response::from_string(digest.clone()));
                } else {
                    let _ = req.respond(Response::empty(StatusCode(404)));
                }
            }
        });
        assert!(run_cli(&tmp, &cfg_path, &["sync"]).status.success());
        armed.store(true, Ordering::SeqCst);
        assert!(run_cli(&tmp, &cfg_path, &["sync", "--force"])
            .status
            .success());
    });

    assert!(!armed.load(Ordering::SeqCst));
    let after = fs::read_to_string(&today_md).unwrap();
    assert!(after.contains("- [x] 展开社区高赞长评 #hn-22"), "{after}");
    let saved = fs::read_to_string(tmp.path().join("briefings/saved.md")).unwrap();
    assert!(saved.contains("#hn-22"), "{saved}");
}

#[test]
fn v050_bad_dates_kinds_and_huge_windows_fail_cleanly() {
    let tmp = TempDir::new().unwrap();
    let (addr, handle) = spawn_route_server(vec![]);
    let cfg_path = write_cli_config(&tmp, &addr, 0);
    let today_md = tmp.path().join("briefings/today.md");
    fs::create_dir_all(today_md.parent().unwrap()).unwrap();
    fs::write(&today_md, "keep me\n").unwrap();
    for date in ["2026-13-99", "2026-1-2", "tomorrow", "2020-01-01"] {
        let out = run_cli(&tmp, &cfg_path, &["sync", "--date", date]);
        assert!(!out.status.success(), "{date} must fail");
        assert_eq!(fs::read_to_string(&today_md).unwrap(), "keep me\n");
    }
    let out = run_cli(&tmp, &cfg_path, &["radar", "--offline", "--kind", "paper"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown radar kind"));
    for args in [
        ["audit", "kafka", "--offline", "--days", "4294967295"].as_slice(),
        [
            "radar",
            "--topic",
            "kafka",
            "--offline",
            "--days",
            "4294967295",
        ]
        .as_slice(),
        ["prune", "--keep-days", "4294967295"].as_slice(),
    ] {
        let out = run_cli(&tmp, &cfg_path, args);
        assert!(out.status.success(), "{args:?}: {out:?}");
    }
    handle.join().unwrap();
}

#[test]
fn v050_missed_days_are_archived_and_refetched_until_final() {
    let mut routes = Vec::new();
    for n in 1..=5 {
        for prefix in ["", "/zh"] {
            routes.push((
                format!("{prefix}/digest/{}.md", days_ago(n)),
                digest_md(&days_ago(n), &[100 + n]),
            ));
        }
    }
    let (addr, handle) = spawn_route_server(routes);
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, &addr);
    let client = ZeliClient::new(&cfg).unwrap();

    // A new user starts with yesterday, not with a crawl of the past week.
    let fresh = Store::open(&tmp.path().join("fresh.sqlite3")).unwrap();
    assert_eq!(
        client.settle_recent_days(&fresh, &cfg).unwrap(),
        [days_ago(1)]
    );

    // The archive ends four days ago (machine asleep): the gap is filled, nothing older is touched.
    let store = Store::open(&cfg.db_path()).unwrap();
    store
        .ingest_digest_entries(
            &days_ago(4),
            "en",
            &[entry(104, 1, "Old", "x")],
            1,
            Utc::now().timestamp(),
        )
        .unwrap();
    let settled = client.settle_recent_days(&store, &cfg).unwrap();
    assert_eq!(settled, [1, 2, 3, 4].map(days_ago));
    assert_eq!(
        store.get_story(102).unwrap().unwrap().first_seen_date,
        days_ago(2)
    );
    assert!(store.get_story(105).unwrap().is_none());

    // Yesterday's scores still move, so it is not final yet; older days are.
    assert!(!store
        .is_immutable_digest_synced(&days_ago(1), "en")
        .unwrap());
    assert!(store
        .is_immutable_digest_synced(&days_ago(2), "en")
        .unwrap());
    assert!(client.settle_recent_days(&store, &cfg).unwrap().is_empty());
    handle.join().unwrap();
}

#[test]
fn v050_rolling_latest_header_provides_the_date() {
    let md = "# Hacker News · Past 24 Hours\n\n> 1 stories from the past 24 hours, ranked by points · language: en\n\
              > Refreshed: 2026-12-23 12:16 UTC\n\n## 1. Story\n\n▲ 5 · 💬 1 · [HN](https://news.ycombinator.com/item?id=9)\n\nBody.\n";
    let parsed = parse_digest_md(md).unwrap();
    assert_eq!(parsed.date.as_deref(), Some("2026-12-23"));
    assert_eq!(parsed.language.as_deref(), Some("en"));
    assert_eq!(parsed.entries.len(), 1);
}

#[test]
fn v050_mcp_survives_undecodable_and_oversized_lines() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let mut input = b"\xff\xfe not utf-8\n".to_vec();
    input.extend(std::iter::repeat_n(b'x', 3 * 1024 * 1024));
    input.extend_from_slice(b"\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n");
    let mut out = Vec::new();
    serve_mcp_stdio(Cursor::new(input), &mut out, &store, None, &cfg).unwrap();
    let lines: Vec<Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["error"]["code"], -32700);
    assert_eq!(lines[1]["error"]["code"], -32700);
    assert_eq!(lines[2]["id"], 1);
}

#[test]
fn v050_focus_ignores_keywords_that_only_appear_in_summaries() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let today = days_ago(0);
    store
        .ingest_digest_entries(
            &today,
            "en",
            &[
                entry(1, 1, "A history of lighthouses", "Rust and SQLite come up."),
                entry(2, 2, "Rust in the kernel", "Text."),
            ],
            1,
            Utc::now().timestamp(),
        )
        .unwrap();
    let triage = pressrun::config::TriageRules {
        focus_keywords: vec!["rust".into(), "sqlite".into()],
        ..cfg.triage.clone()
    };
    let bucket =
        |id| pressrun::briefing::classify_story(&store.get_story(id).unwrap().unwrap(), &triage);
    assert_ne!(bucket(1), pressrun::briefing::StoryBucket::Focus);
    assert_eq!(bucket(2), pressrun::briefing::StoryBucket::Focus);
}

#[test]
fn v050_recovered_days_get_an_archive_file_even_if_latest_fails() {
    let yesterday = days_ago(1);
    let (addr, handle) = spawn_route_server(vec![
        (
            format!("/digest/{yesterday}.md"),
            digest_md(&yesterday, &[31]),
        ),
        // Format drift: makes the rest of this sync fail after yesterday was stored.
        (
            "/digest/latest.md".into(),
            "# Hacker News\n\n## 1. Story\n\nno meta line\n".into(),
        ),
    ]);
    let tmp = TempDir::new().unwrap();
    let cfg_path = write_cli_config(&tmp, &addr, 0);
    assert!(!run_cli(&tmp, &cfg_path, &["sync"]).status.success());
    let archive = tmp.path().join(format!("briefings/archive/{yesterday}.md"));
    assert!(fs::read_to_string(archive).unwrap().contains("#hn-31"));
    handle.join().unwrap();
}

#[test]
fn v051_placeholder_tells_missing_pages_from_missing_comments() {
    let tmp = TempDir::new().unwrap();
    let young = parse_story_md(&fixture_str("story_young_50661646.md")).unwrap();
    let (addr, handle) = spawn_route_server(vec![(
        format!("/zh/story/{}.md", young.id),
        fixture_str("story_young_50661646.md"),
    )]);
    let cfg = test_config(&tmp, &addr);
    let store = Store::open(&cfg.db_path()).unwrap();
    let client = ZeliClient::new(&cfg).unwrap();
    let today = days_ago(0);
    store
        .ingest_digest_entries(
            &today,
            "zh",
            &[
                entry(1, 1, "未收录", "甲"),
                entry(young.id, 2, "无评论", "乙"),
            ],
            1,
            Utc::now().timestamp(),
        )
        .unwrap();
    let block = |id: i64| {
        store.set_user_checked(id, true).unwrap();
        client.hydrate_story(&store, id, 2_000, 36, false).unwrap();
        let story = store.get_story(id).unwrap().unwrap();
        render_briefing_markdown(&today, &[story], &cfg.triage, &cfg.base_url)
    };
    let missing = block(1);
    assert!(missing.contains("尚未取到该帖的 Zeli 详情页"), "{missing}");
    let silent = block(young.id);
    assert!(
        silent.contains("Zeli 已收录该帖，但暂无评论译文"),
        "{silent}"
    );
    for md in [missing, silent] {
        assert!(md.contains("有了译文会写到这里和 `saved.md`"), "{md}");
    }
    handle.join().unwrap();
}

#[test]
fn v051_stories_without_comments_do_not_starve_older_checked_ones() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let now_ts = Utc::now().timestamp();
    let young = parse_story_md(&fixture_str("story_young_50661646.md")).unwrap();
    assert!(young.comments_md.is_none());
    let newer: Vec<DigestEntry> = (1..=12).map(|i| entry(i, i as u32, "新帖", "甲")).collect();
    store
        .ingest_digest_entries(&days_ago(1), "zh", &newer, 1, now_ts)
        .unwrap();
    store
        .ingest_digest_entries(&days_ago(3), "zh", &[entry(99, 1, "旧帖", "乙")], 1, now_ts)
        .unwrap();
    for id in (1..=12).chain([99]) {
        store.set_user_checked(id, true).unwrap();
    }
    // Two hourly rounds in which every fetched page still has no comments.
    let mut tried = Vec::new();
    for round in 1..=2 {
        let ts = now_ts + round * 3_600;
        for id in store.list_pending_checked_story_ids(ts, 10).unwrap() {
            let mut detail = young.clone();
            detail.id = id;
            store.apply_story_detail(&detail, None, 36, ts).unwrap();
            tried.push(id);
        }
    }
    assert!(tried.contains(&99), "{tried:?}");

    // A failed fetch moves to the back of the queue as well.
    let client = ZeliClient::new(&cfg).unwrap();
    store.set_user_checked(99, false).unwrap();
    let failing = Store::open(&tmp.path().join("failing.sqlite3")).unwrap();
    failing
        .ingest_digest_entries(&days_ago(1), "zh", &newer, 1, now_ts)
        .unwrap();
    for id in 1..=12 {
        failing.set_user_checked(id, true).unwrap();
    }
    let first = failing.list_pending_checked_story_ids(now_ts, 10).unwrap();
    pressrun::briefing::hydrate_pending_checked_stories(&failing, &client, &cfg).unwrap();
    let second = failing
        .list_pending_checked_story_ids(now_ts + 60, 2)
        .unwrap();
    assert!(second.iter().all(|id| !first.contains(id)), "{second:?}");
}

#[test]
fn v051_failed_archive_write_is_repaired_by_the_next_sync() {
    let yesterday = days_ago(1);
    let (addr, handle) = spawn_route_server(vec![
        (
            format!("/digest/{yesterday}.md"),
            digest_md(&yesterday, &[31]),
        ),
        (
            format!("/zh/digest/{yesterday}.md"),
            digest_md(&yesterday, &[31]),
        ),
        ("/digest/latest.md".into(), digest_md(&days_ago(0), &[32])),
        (
            "/zh/digest/latest.md".into(),
            digest_md(&days_ago(0), &[32]),
        ),
    ]);
    let tmp = TempDir::new().unwrap();
    let cfg_path = write_cli_config(&tmp, &addr, 0);
    // A plain file where the archive directory belongs makes the write fail.
    let archive_dir = tmp.path().join("briefings/archive");
    fs::create_dir_all(archive_dir.parent().unwrap()).unwrap();
    fs::write(&archive_dir, "in the way").unwrap();
    assert!(!run_cli(&tmp, &cfg_path, &["sync"]).status.success());

    fs::remove_file(&archive_dir).unwrap();
    assert!(run_cli(&tmp, &cfg_path, &["sync"]).status.success());
    let archived = fs::read_to_string(archive_dir.join(format!("{yesterday}.md"))).unwrap();
    assert!(archived.contains("#hn-31"), "{archived}");
    handle.join().unwrap();
}

#[test]
fn v051_radar_reports_failed_refreshes_and_coverage() {
    use pressrun::mcp::build_recent_radar_report;
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let client = ZeliClient::new(&cfg).unwrap();
    let radar = |client: Option<&ZeliClient>, topic: &str, kind: &str| {
        build_recent_radar_report(&store, client, &cfg, Some(topic), kind, 30, 500).unwrap()
    };

    let empty = radar(Some(&client), "nothing", "all");
    assert!(empty.contains("未找到"), "{empty}");
    assert!(
        empty.contains("日报帖子 尚无数据 · 论文 尚无数据"),
        "{empty}"
    );
    assert!(
        empty.contains("本次刷新失败：Show HN 榜、每日论文"),
        "{empty}"
    );

    let now_ts = Utc::now().timestamp();
    let day = days_ago(2);
    store
        .ingest_digest_entries(&day, "zh", &[entry(1, 1, "Kafka 复盘", "甲")], 1, now_ts)
        .unwrap();
    // Stories and papers are never mixed up, and hits carry the warning too.
    let papers = radar(None, "nothing", "papers");
    assert!(papers.contains("论文 尚无数据"), "{papers}");
    assert!(!papers.contains("日报帖子"), "{papers}");
    assert!(papers.contains("离线模式，未刷新：每日论文"), "{papers}");
    let ratioed = radar(None, "nothing", "ratioed");
    assert!(
        ratioed.contains(&format!("日报帖子 {day} .. {day}")),
        "{ratioed}"
    );
    assert!(!ratioed.contains("论文 "), "{ratioed}");
    let hit = radar(Some(&client), "Kafka", "all");
    assert!(
        hit.contains("Kafka 复盘") && hit.contains("本次刷新失败"),
        "{hit}"
    );

    // Fresh feeds: no warning.
    for feed in [
        "/api/hn-content?type=show&locale=zh",
        "/api/daily-papers-content?locale=zh",
    ] {
        store.record_endpoint_poll(feed, None, now_ts).unwrap();
    }
    let fresh = radar(None, "Kafka", "all");
    assert!(!fresh.contains('⚠'), "{fresh}");
}

/// Runs a bare `pressrun` until `ready` holds, then stops it with SIGTERM and returns its stderr.
fn run_bare_until(tmp: &TempDir, cfg_path: &Path, mut ready: impl FnMut() -> bool) -> String {
    let child = std::process::Command::new(env!("CARGO_BIN_EXE_pressrun"))
        .arg("--config")
        .arg(cfg_path)
        .env("HOME", tmp.path())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !ready() && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "{stderr}");
    stderr
}

#[test]
fn v100_bare_command_syncs_watches_and_yields_to_a_running_daemon() {
    let tmp = TempDir::new().unwrap();
    let today = days_ago(0);
    let (addr, handle) =
        spawn_route_server(vec![("/digest/latest.md".into(), digest_md(&today, &[41]))]);
    let cfg_path = write_cli_config(&tmp, &addr, 0);
    let cfg = AppConfig::load(Some(&cfg_path)).unwrap();

    // The first run writes today.md, then a saved tick bookmarks the story without a further command.
    let mut ticked = false;
    let log = run_bare_until(&tmp, &cfg_path, || {
        let Ok(md) = fs::read_to_string(cfg.today_md_path()) else {
            return false;
        };
        // Ticking again is harmless; the watcher may not be up at the first attempt.
        if md.contains("- [ ] 展开社区高赞长评 #hn-41") {
            fs::write(
                cfg.today_md_path(),
                md.replace(
                    "- [ ] 展开社区高赞长评 #hn-41",
                    "- [x] 展开社区高赞长评 #hn-41",
                ),
            )
            .unwrap();
            ticked = true;
        }
        ticked
            && fs::read_to_string(cfg.saved_md_path()).is_ok_and(|saved| saved.contains("#hn-41"))
    });
    let saved = fs::read_to_string(cfg.saved_md_path()).unwrap_or_default();
    assert!(saved.contains("#hn-41"), "{log}\n{saved}");
    assert!(log.contains("tick a box in"), "{log}");
    handle.join().unwrap();

    // While a daemon holds the lock, a bare run points at today.md instead of failing.
    let _lock = DaemonLock::acquire(&cfg.daemon_lock_path()).unwrap();
    let out = run_cli(&tmp, &cfg_path, &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("already running") && stderr.contains("today.md"),
        "{stderr}"
    );
}

#[test]
fn v100_help_and_example_config_stay_short_while_everything_still_works() {
    let tmp = TempDir::new().unwrap();
    let cfg_path = write_cli_config(&tmp, "http://127.0.0.1:9", 0);
    let help = String::from_utf8(run_cli(&tmp, &cfg_path, &["--help"]).stdout).unwrap();
    let listed: Vec<&str> = help
        .lines()
        .skip_while(|l| !l.starts_with("Commands:"))
        .skip(1)
        .take_while(|l| !l.is_empty())
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    assert_eq!(listed, ["audit", "status", "mcp", "service", "help"]);
    for hidden in ["sync", "reconcile", "radar", "prune"] {
        assert!(help.contains(hidden), "{help}");
        let out = run_cli(&tmp, &cfg_path, &[hidden, "--help"]);
        assert!(out.status.success(), "{hidden}");
    }

    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let example = AppConfig::load(Some(&root.join("config.example.toml"))).unwrap();
    let defaults = AppConfig::default();
    assert_eq!(example.briefings_dir, defaults.briefings_dir);
    assert_eq!(
        example.triage.focus_keywords,
        defaults.triage.focus_keywords
    );
    // Every key stays documented, in both languages.
    let all_keys = serde_json::to_value(&defaults).unwrap();
    for readme in ["README.md", "README.zh-CN.md"] {
        let text = fs::read_to_string(root.join(readme)).unwrap();
        for table in [&all_keys, &all_keys["triage"]] {
            for key in table.as_object().unwrap().keys() {
                assert!(text.contains(key.as_str()), "{readme} lacks `{key}`");
            }
        }
    }
}

#[test]
fn v100_install_launchd_replaces_the_running_agent() {
    use pressrun::launchd::start_launch_agent;
    use std::os::unix::process::ExitStatusExt;
    let reply = |code: i32, stderr: &str| std::process::Output {
        status: std::process::ExitStatus::from_raw(code << 8),
        stdout: Vec::new(),
        stderr: stderr.as_bytes().to_vec(),
    };
    let plist = Path::new("/tmp/a b.plist");
    let domain = format!("gui/{}", unsafe { libc::getuid() });

    // Not loaded yet (bootout fails), and the old daemon needs a moment to go away.
    let mut calls: Vec<Vec<String>> = Vec::new();
    start_launch_agent("x.y", plist, Duration::ZERO, |args| {
        calls.push(args.iter().map(|a| a.to_string()).collect());
        Ok(reply(if calls.len() < 3 { 5 } else { 0 }, "busy"))
    })
    .unwrap();
    let bootstrap = vec![
        "bootstrap".to_string(),
        domain.clone(),
        "/tmp/a b.plist".into(),
    ];
    assert_eq!(
        calls,
        [
            vec!["bootout".to_string(), format!("{domain}/x.y")],
            bootstrap.clone(),
            bootstrap
        ]
    );

    let err = start_launch_agent("x.y", plist, Duration::ZERO, |_| Ok(reply(5, "no GUI")))
        .unwrap_err()
        .to_string();
    assert!(err.contains("no GUI") && err.contains("a b.plist"), "{err}");

    // `--output` only writes the file.
    let tmp = TempDir::new().unwrap();
    let cfg_path = write_cli_config(&tmp, "http://127.0.0.1:9", 0);
    let dest = tmp.path().join("out.plist");
    let args = [
        "service",
        "install-launchd",
        "--output",
        dest.to_str().unwrap(),
    ];
    let out = run_cli(&tmp, &cfg_path, &args);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && dest.exists(), "{stderr}");
    assert!(!stderr.contains("running in the background"), "{stderr}");
}

/// Seeds a past day with two stories and writes its archive file, as a sync would.
fn seed_edition(
    cfg: &AppConfig,
    store: &Store,
    age: i64,
    ids: impl IntoIterator<Item = i64>,
) -> (String, PathBuf) {
    let day = days_ago(age);
    let now_ts = Utc::now().timestamp();
    let names = "一二三四五六七八九十"
        .chars()
        .zip("甲乙丙丁戊己庚辛壬癸".chars());
    let entries: Vec<_> = (1..)
        .zip(ids.into_iter().zip(names))
        .map(|(rank, (id, (title, text)))| entry(id, rank, &title.to_string(), &text.to_string()))
        .collect();
    store
        .ingest_digest_entries(&day, "zh", &entries, 1, now_ts)
        .unwrap();
    let stories = ensure_buckets_pinned(store, &day, &cfg.triage).unwrap();
    let path = cfg.archive_md_path(&day);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let md = render_briefing_markdown(&day, &stories, &cfg.triage, &cfg.base_url);
    fs::write(&path, md).unwrap();
    (day, path)
}

fn toggle(path: &Path, id: i64, from: &str, to: &str) {
    let md = fs::read_to_string(path).unwrap();
    let (old, new) = (
        format!("- [{from}] 展开社区高赞长评 #hn-{id}\n"),
        format!("- [{to}] 展开社区高赞长评 #hn-{id}\n"),
    );
    assert!(md.contains(&old), "{md}");
    fs::write(path, md.replace(&old, &new)).unwrap();
}

#[test]
fn v110_running_pressrun_picks_up_archive_ticks() {
    let tmp = TempDir::new().unwrap();
    let today = days_ago(0);
    let (addr, handle) =
        spawn_route_server(vec![("/digest/latest.md".into(), digest_md(&today, &[81]))]);
    let cfg_path = write_cli_config(&tmp, &addr, 0);
    let cfg = AppConfig::load(Some(&cfg_path)).unwrap();
    let store = Store::open(&cfg.db_path()).unwrap();
    let (yesterday, archive) = seed_edition(&cfg, &store, 1, [71, 72]);
    // Ticked before pressrun starts, in an edition too old to be fetched and rewritten anyway.
    let (_, older) = seed_edition(&cfg, &store, 10, [61, 62]);
    toggle(&older, 61, " ", "x");

    let saved = |id: &str| {
        fs::read_to_string(cfg.saved_md_path()).is_ok_and(|s| s.contains(&format!("#hn-{id}")))
    };
    let mut ticked = false;
    let log = run_bare_until(&tmp, &cfg_path, || {
        if !ticked && cfg.today_md_path().exists() && saved("61") {
            // Give the watcher a moment, then tick while it runs.
            thread::sleep(Duration::from_millis(500));
            toggle(&archive, 72, " ", "x");
            ticked = true;
        }
        ticked && saved("72")
    });
    assert!(saved("61") && saved("72"), "{log}");
    for path in [&older, &archive] {
        let md = fs::read_to_string(path).unwrap();
        assert_eq!(md.matches("<details open>").count(), 1, "{md}");
    }
    let today_md = fs::read_to_string(cfg.today_md_path()).unwrap();
    assert!(
        today_md.contains(&format!("[{yesterday}](archive/{yesterday}.md)")),
        "{today_md}"
    );
    handle.join().unwrap();
}

#[test]
fn v110_lagging_copies_never_undo_a_tick() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let (yesterday, archive) = seed_edition(&cfg, &store, 1, [71, 72]);
    let today_path = cfg.today_md_path();
    let today = days_ago(0);
    // `today.md` carries yesterday over, so both files show the same stories.
    fs::write(
        &today_path,
        pressrun::briefing::render_today(&store, &cfg, &today, &[]).unwrap(),
    )
    .unwrap();
    // A fresh guard each time: separate `pressrun reconcile` runs share no memory.
    let reconcile = |path: &Path, date: &str| {
        reconcile_briefing_file(&store, None, &cfg, date, path, &mut SelfWriteGuard::new()).unwrap()
    };
    let checked = |id: i64| store.get_story(id).unwrap().unwrap().user_checked;

    toggle(&today_path, 71, " ", "x");
    reconcile(&today_path, &today);
    toggle(&archive, 72, " ", "x"); // still shows an empty box for 71
    reconcile(&archive, &yesterday);
    assert!(checked(71) && checked(72));
    reconcile(&today_path, &today); // held an empty box for 72 until now
    assert!(checked(71) && checked(72));

    // Unticking works from either file, and the other one does not tick it again.
    toggle(&archive, 71, "x", " ");
    reconcile(&archive, &yesterday);
    assert!(!checked(71) && checked(72));
    reconcile(&today_path, &today);
    assert!(!checked(71) && checked(72));
    assert!(store.get_story(71).unwrap().unwrap().bookmarked);
}

#[test]
fn v110_refreshing_an_archive_keeps_its_ticks() {
    let yesterday = days_ago(1);
    let (addr, handle) = spawn_route_server(vec![
        (
            format!("/digest/{yesterday}.md"),
            digest_md(&yesterday, &[71, 72]),
        ),
        ("/digest/latest.md".into(), digest_md(&days_ago(0), &[81])),
    ]);
    let tmp = TempDir::new().unwrap();
    let cfg_path = write_cli_config(&tmp, &addr, 0);
    let cfg = AppConfig::load(Some(&cfg_path)).unwrap();
    let (_, archive) = seed_edition(&cfg, &Store::open(&cfg.db_path()).unwrap(), 1, [71, 72]);
    toggle(&archive, 72, " ", "x");
    // Yesterday has not been fetched since it closed, so this sync rewrites its file.
    let out = run_cli(&tmp, &cfg_path, &["sync"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let md = fs::read_to_string(&archive).unwrap();
    assert!(md.contains("Story 72"), "rewritten: {md}");
    assert!(md.contains("- [x] 展开社区高赞长评 #hn-72"), "{md}");
    assert!(fs::read_to_string(cfg.saved_md_path())
        .unwrap()
        .contains("#hn-72"));
    handle.join().unwrap();
}

#[test]
fn v110_first_run_offline_and_misspelt_settings_are_reported_plainly() {
    let tmp = TempDir::new().unwrap();
    let cfg_path = write_cli_config(&tmp, "http://127.0.0.1:9", 0);
    assert!(run_cli(&tmp, &cfg_path, &["status"]).stderr.is_empty());
    let toml = fs::read_to_string(&cfg_path).unwrap();
    fs::write(
        &cfg_path,
        format!("breifings_dir = \"x\"\n{toml}\n[triage]\nfocus_keyword = [\"x\"]\n"),
    )
    .unwrap();
    // Without today.md there is nothing to tick yet.
    let started = std::time::Instant::now();
    let log = run_bare_until(&tmp, &cfg_path, || {
        started.elapsed() > Duration::from_secs(3)
    });
    assert!(log.contains("initial sync deferred"), "{log}");
    assert!(!log.contains("tick a box"), "{log}");
    for key in ["`breifings_dir`", "`triage.focus_keyword`"] {
        assert!(log.contains(&format!("unknown setting {key}")), "{log}");
    }
}

fn thread_json() -> String {
    let long = |s: &str| format!("<p>{s} {}", "and here is why it matters. ".repeat(4));
    let reply = json!({ "id": 9, "author": "r", "text": "reply", "children": [] });
    json!({
        "id": 71, "author": "op", "text": null, "children": [
            { "id": 1, "author": "quiet", "text": long("Nobody answered this"), "children": [] },
            { "id": 2, "author": "busy", "text": long("Use a &lt;textarea&gt; here"), "children": [reply, reply] },
            { "id": 3, "author": "short", "text": "+1", "children": [reply, reply, reply] },
            { "id": 4, "author": null, "text": null, "children": [] },
        ]
    })
    .to_string()
}

fn story_page(id: i64, comment: &str) -> String {
    format!(
        "# 标题\n\n> Hacker News story {id} · language: zh · submitted {}\n\n▲ 10 · by x · 💬 5\n\n## Summary\n\n摘要\n\n\
         ## HN discussion (1 comments)\n\n### [bob](<https://news.ycombinator.com/item?id=9>)\n\n> {comment}\n",
        days_ago(1)
    )
}

#[test]
fn v120_original_comments_fill_in_until_the_translation_arrives() {
    let tmp = TempDir::new().unwrap();
    let digest = (
        "/digest/latest.md".to_string(),
        digest_md(&days_ago(0), &[81]),
    );
    let (addr, handle) = spawn_route_server(vec![
        digest.clone(),
        ("/api/v1/items/71".into(), thread_json()),
    ]);
    let cfg_path = write_cli_config(&tmp, &addr, 0);
    let toml = fs::read_to_string(&cfg_path).unwrap();
    fs::write(
        &cfg_path,
        toml.replace("algolia_fallback = false", "algolia_fallback = true"),
    )
    .unwrap();
    let cfg = AppConfig::load(Some(&cfg_path)).unwrap();
    // An edition old enough that no sync rewrites it by itself.
    let (_, archive) = seed_edition(&cfg, &Store::open(&cfg.db_path()).unwrap(), 10, [71, 72]);
    toggle(&archive, 71, " ", "x");
    assert!(run_cli(&tmp, &cfg_path, &["sync"]).status.success());
    handle.join().unwrap();

    let saved = fs::read_to_string(cfg.saved_md_path()).unwrap();
    let md = fs::read_to_string(&archive).unwrap();
    for text in [&saved, &md] {
        assert!(text.contains("HN 原文评论"), "{text}");
        let busy = text.find("**[busy](https://news.ycombinator.com/item?id=2)**");
        assert!(busy.unwrap() < text.find("**[quiet]").unwrap(), "{text}");
        assert!(!text.contains("[short]") && !text.contains("暂无评论译文"));
        assert!(text.contains("Use a \\<textarea>"), "{text}");
    }
    // Algolia text never enters `stories`, and pruning keeps what a saved story has to show.
    let mut store = Store::open(&cfg.db_path()).unwrap();
    assert!(store.get_story(71).unwrap().unwrap().comments_md.is_none());
    store.save_original_comments(72, "unsaved", 0).unwrap();
    let (kept, _) = store.original_comments(71).unwrap();
    store.save_original_comments(71, &kept, 0).unwrap();
    store.prune_old_records(90, Utc::now().timestamp()).unwrap();
    assert!(store.original_comments(71).is_some() && store.original_comments(72).is_none());

    // The translation arrives: it replaces the originals, in the archive as well.
    rusqlite::Connection::open(cfg.db_path())
        .unwrap()
        .execute("UPDATE stories SET next_retry_at = 0", [])
        .unwrap();
    let (addr, handle) = spawn_route_server(vec![
        digest,
        ("/zh/story/71.md".into(), story_page(71, "译文来了")),
    ]);
    let toml = fs::read_to_string(&cfg_path).unwrap();
    fs::write(&cfg_path, toml.replace(&cfg.base_url, &addr)).unwrap();
    assert!(run_cli(&tmp, &cfg_path, &["sync"]).status.success());
    for path in [&archive, &cfg.saved_md_path()] {
        let text = fs::read_to_string(path).unwrap();
        assert!(text.contains("> 译文来了"), "{text}");
        assert!(!text.contains("HN 原文评论"), "{text}");
    }
    handle.join().unwrap();
}

#[test]
fn v120_disabled_or_unreachable_algolia_leaves_the_plain_placeholder() {
    for enabled in [false, true] {
        let (addr, handle) = spawn_route_server(vec![]);
        let tmp = TempDir::new().unwrap();
        let mut cfg = test_config(&tmp, &addr);
        cfg.algolia_fallback = enabled;
        let store = Store::open(&cfg.db_path()).unwrap();
        let (day, archive) = seed_edition(&cfg, &store, 1, 71..=80);
        for id in 71..=80 {
            toggle(&archive, id, " ", "x");
        }
        let client = ZeliClient::new(&cfg).unwrap();
        let mut guard = SelfWriteGuard::new();
        reconcile_briefing_file(&store, Some(&client), &cfg, &day, &archive, &mut guard).unwrap();
        let md = fs::read_to_string(&archive).unwrap();
        assert_eq!(md.matches("尚未取到该帖的 Zeli 详情页").count(), 10, "{md}");
        drop(client);
        // After a failure only the requests already under way finish, however long the batch is.
        let asked = handle.join().unwrap();
        let algolia = asked.iter().filter(|u| u.contains("/items/")).count();
        let expected = if enabled { 1..=4 } else { 0..=0 };
        assert!(expected.contains(&algolia), "{asked:?}");
    }
}

#[test]
fn v120_upstream_tags_cannot_swallow_the_page() {
    use pressrun::briefing::escape_html_tags;
    for (raw, escaped) in [
        ("在 <pre> 和 </b> 中", "在 \\<pre> 和 \\</b> 中"),
        ("a < b, 1<2, `<pre>` ok", "a < b, 1<2, `<pre>` ok"),
        ("[x](<https://e.com>) \\<i>", "[x](<https://e.com>) \\<i>"),
        ("```\n<div>\n``` <div>", "```\n<div>\n``` \\<div>"),
        ("lone ` then <b>", "lone ` then \\<b>"),
        ("末尾\\", "末尾\\"),
    ] {
        assert_eq!(escape_html_tags(raw), escaped);
    }
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let day = days_ago(0);
    let tagged = entry(1, 1, "用 <select> 标签", "甚至 <textarea> 中");
    store
        .ingest_digest_entries(&day, "zh", &[tagged], 1, 1)
        .unwrap();
    store.set_user_checked(1, true).unwrap();
    let stories = ensure_buckets_pinned(&store, &day, &cfg.triage).unwrap();
    reconcile_saved_bookmarks_file(&store, &cfg, &mut SelfWriteGuard::new()).unwrap();
    for md in [
        render_briefing_markdown(&day, &stories, &cfg.triage, &cfg.base_url),
        fs::read_to_string(cfg.saved_md_path()).unwrap(),
    ] {
        assert!(
            md.contains("\\<select>") && md.contains("\\<textarea>"),
            "{md}"
        );
    }
}

#[test]
fn v120_audit_never_attributes_quoted_text_to_the_commenter() {
    let filler = "I would rather keep what we have because it has worked for many years.";
    let hits = vec![
        algolia_comment(
            1,
            10,
            "Tools",
            &format!("&gt; Kafka crashed in production and we migrated.<p>{filler}"),
        ),
        algolia_comment(
            2,
            11,
            "Brokers",
            &format!(
                "&gt; Is it any good?<p>Kafka crashed in production and we migrated. {filler}"
            ),
        ),
        algolia_comment(
            3,
            12,
            "Usage",
            &format!("&gt;90% of our Kafka cost was storage in production. {filler}"),
        ),
    ];
    let (addr, handle) = spawn_route_server(vec![(
        "/api/v1/search".into(),
        json!({ "hits": hits }).to_string(),
    )]);
    let tmp = TempDir::new().unwrap();
    let mut cfg = test_config(&tmp, &addr);
    cfg.algolia_fallback = true;
    let store = Store::open(&cfg.db_path()).unwrap();
    let client = ZeliClient::new(&cfg).unwrap();
    let report = build_skeptic_audit_report(&store, Some(&client), &cfg, "kafka", 180).unwrap();
    assert!(!report.contains("item?id=1)"), "{report}");
    assert!(
        report.contains("item?id=2)") && report.contains(">90% of our Kafka"),
        "{report}"
    );
    assert!(!report.contains("Is it any good"), "{report}");
    drop(client);
    handle.join().unwrap();
}

#[test]
fn v120_radar_lists_stories_about_the_topic_first() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    for (age, e) in [
        (0, entry(1, 1, "黏土动画", "agent 也能调用")),
        (3, entry(2, 1, "测试你的 Agent", "红队引擎")),
    ] {
        store
            .ingest_digest_entries(&days_ago(age), "zh", &[e], 1, 1)
            .unwrap();
    }
    let ids = |topic| -> Vec<i64> {
        let found = store.search_radar_stories(topic, false, false, 14, 5);
        found.unwrap().iter().map(|s| s.id).collect()
    };
    assert_eq!(ids(Some("agent")), [2, 1]);
    assert_eq!(ids(None), [1, 2]);
}

#[test]
fn v120_dated_sync_leaves_today_alone_and_errors_name_the_path() {
    let tmp = TempDir::new().unwrap();
    let day = days_ago(3);
    let (addr, handle) = spawn_route_server(vec![
        (format!("/digest/{day}.md"), digest_md(&day, &[31])),
        ("/digest/latest.md".into(), digest_md(&days_ago(0), &[81])),
    ]);
    let cfg_path = write_cli_config(&tmp, &addr, 0);
    let cfg = AppConfig::load(Some(&cfg_path)).unwrap();
    assert!(run_cli(&tmp, &cfg_path, &["sync"]).status.success());
    let today_md = fs::read_to_string(cfg.today_md_path()).unwrap();
    let out = run_cli(&tmp, &cfg_path, &["sync", "--date", &day]);
    let log = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        out.status.success() && log.contains(&format!("archive/{day}.md")),
        "{log}"
    );
    assert!(cfg.archive_md_path(&day).exists());
    assert_eq!(fs::read_to_string(cfg.today_md_path()).unwrap(), today_md);

    let store = Store::open(&cfg.db_path()).unwrap();
    store.set_user_checked(81, true).unwrap();
    let out = run_cli(&tmp, &cfg_path, &["status"]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    for line in [
        "Running:    no; run `pressrun`",
        &format!("Last sync:  just now (edition {})", days_ago(0)),
        "Waiting:    1 ticked",
    ] {
        assert!(text.contains(line), "{text}");
    }

    let missing = tmp.path().join("nope.toml");
    let bad = tmp.path().join("bad.toml");
    fs::write(&bad, "briefings_dir = 3\n").unwrap();
    for path in [&missing, &bad] {
        let out = run_cli(&tmp, path, &["status"]);
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(
            !out.status.success() && err.contains(path.to_str().unwrap()),
            "{err}"
        );
    }
    // A file where the briefings folder should be.
    let blocked = tmp.path().join("bad.toml/briefings");
    let out = run_cli(
        &tmp,
        &cfg_path,
        &["--briefings-dir", blocked.to_str().unwrap(), "sync"],
    );
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        !out.status.success() && err.contains("bad.toml/briefings"),
        "{err}"
    );
    handle.join().unwrap();
}

#[test]
fn v121_audit_prefers_the_spelling_the_user_typed() {
    // The false friends score higher (they mention production, migration, bugs and cost).
    let filler = "and that is how it has been for as long as I can remember.";
    let mut hits: Vec<Value> = (1..=4)
        .map(|i| {
            let text =
                format!("{i} linear algebra bugs in production cost us a slow migration, {filler}");
            algolia_comment(i, 10 + i, "Math", &text)
        })
        .collect();
    for i in 5..=7 {
        let text = format!("{i} We moved our tickets to Linear in production last year, {filler}");
        hits.push(algolia_comment(i, 10 + i, "Trackers", &text));
    }
    let run = |hits: &[Value], subject: &str| {
        let (addr, handle) = spawn_route_server(vec![(
            "/api/v1/search".into(),
            json!({ "hits": hits }).to_string(),
        )]);
        let tmp = TempDir::new().unwrap();
        let mut cfg = test_config(&tmp, &addr);
        cfg.algolia_fallback = true;
        let store = Store::open(&cfg.db_path()).unwrap();
        let client = ZeliClient::new(&cfg).unwrap();
        // A lower-case search first: its cached quotes must not answer for the other spelling.
        build_skeptic_audit_report(&store, Some(&client), &cfg, "linear", 180).unwrap();
        let report = build_skeptic_audit_report(&store, Some(&client), &cfg, subject, 180).unwrap();
        drop(client);
        handle.join().unwrap();
        report
    };
    let report = run(&hits, "Linear");
    assert!(!report.contains("algebra"), "{report}");
    assert_eq!(report.matches("moved our tickets").count(), 3, "{report}");
    assert!(run(&hits, "linear").contains("algebra"));
    // Too few exact ones: other spellings still fill in.
    assert!(run(&hits[..4], "Linear").contains("algebra"));
}

#[test]
fn v121_stories_never_translated_stop_waiting() {
    let untranslated = |id: i64| {
        story_page(id, "")
            .split("## HN")
            .next()
            .unwrap()
            .to_string()
    };
    let (addr, handle) = spawn_route_server(vec![
        ("/zh/story/21.md".into(), untranslated(21)),
        ("/zh/story/51.md".into(), untranslated(51)),
        ("/zh/story/71.md".into(), untranslated(71)),
        ("/api/v1/items/".into(), thread_json()),
        ("/digest/latest.md".into(), digest_md(&days_ago(0), &[81])),
    ]);
    let tmp = TempDir::new().unwrap();
    let cfg_path = write_cli_config(&tmp, &addr, 0);
    let toml = fs::read_to_string(&cfg_path).unwrap();
    fs::write(
        &cfg_path,
        toml.replace("algolia_fallback = false", "algolia_fallback = true"),
    )
    .unwrap();
    let cfg = AppConfig::load(Some(&cfg_path)).unwrap();
    let store = Store::open(&cfg.db_path()).unwrap();
    seed_edition(&cfg, &store, 1, [21, 22]);
    seed_edition(&cfg, &store, 5, [51, 52]);
    let (_, old) = seed_edition(&cfg, &store, 20, [71, 72]);
    // Ticked long ago with an earlier version, so only the background check reaches them.
    for id in [21, 51, 71] {
        store.set_user_checked(id, true).unwrap();
        store.set_bookmarked(id, true).unwrap();
    }
    assert_eq!(store.count_waiting_stories().unwrap(), 3);
    assert!(run_cli(&tmp, &cfg_path, &["sync"]).status.success());

    let wait = |id| store.get_story(id).unwrap().unwrap().next_retry_at - Utc::now().timestamp();
    assert!(wait(21) <= 900, "a fresh story is checked at every sync");
    assert!((86_000..=86_400).contains(&wait(51)), "{}", wait(51));
    assert!(store.get_story(71).unwrap().unwrap().translation_given_up());
    assert_eq!(store.count_waiting_stories().unwrap(), 2);
    let far = Utc::now().timestamp() + 400 * 86_400;
    let due = store.list_pending_checked_story_ids(far, 10).unwrap();
    assert!(due.contains(&51) && !due.contains(&71), "{due:?}");

    // The files say so, and keep the originals and the bookmark.
    let md = fs::read_to_string(&old).unwrap();
    assert!(md.contains("Zeli 没有翻译这篇的评论"), "{md}");
    assert!(md.contains("**[busy]") && !md.contains("自动替换"), "{md}");
    let saved = fs::read_to_string(cfg.saved_md_path()).unwrap();
    assert!(
        saved.contains("Zeli 没有译文") && saved.contains("#hn-71"),
        "{saved}"
    );
    handle.join().unwrap();
}

#[test]
fn v121_giving_up_waits_for_the_original_comments() {
    let page = |id: i64| {
        let md = story_page(id, "")
            .split("## HN")
            .next()
            .unwrap()
            .to_string();
        (format!("/zh/story/{id}.md"), md)
    };
    let (addr, handle) = spawn_route_server(vec![page(71), page(72)]);
    let tmp = TempDir::new().unwrap();
    let mut cfg = test_config(&tmp, &addr);
    cfg.algolia_fallback = true;
    let store = Store::open(&cfg.db_path()).unwrap();
    let (day, archive) = seed_edition(&cfg, &store, 20, [71, 72]);
    store.set_user_checked(71, true).unwrap();
    let client = ZeliClient::new(&cfg).unwrap();
    let changed =
        pressrun::briefing::hydrate_pending_checked_stories(&store, &client, &cfg).unwrap();
    assert!(changed.is_empty(), "{changed:?}");
    // The same when the box is ticked just now.
    toggle(&archive, 72, " ", "x");
    let mut guard = SelfWriteGuard::new();
    reconcile_briefing_file(&store, Some(&client), &cfg, &day, &archive, &mut guard).unwrap();
    for id in [71, 72] {
        let story = store.get_story(id).unwrap().unwrap();
        assert!(!story.translation_given_up(), "{id}");
        assert!(story.next_retry_at > Utc::now().timestamp() + 80_000);
    }
    drop(client);
    handle.join().unwrap();
}

#[test]
fn v121_an_edit_made_while_the_ledger_is_drawn_is_kept() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, "http://127.0.0.1:9");
    let store = Store::open(&cfg.db_path()).unwrap();
    let summary = "很长的摘要。".repeat(400);
    let entries: Vec<_> = (1..=600)
        .map(|id| entry(id, id as u32, "题", &summary))
        .collect();
    store
        .ingest_digest_entries(&days_ago(1), "zh", &entries, 1, 1)
        .unwrap();
    for id in 1..=600 {
        store.set_bookmarked(id, true).unwrap();
    }
    let path = cfg.saved_md_path();
    reconcile_saved_bookmarks_file(&store, &cfg, &mut SelfWriteGuard::new()).unwrap();
    let untick = |id: i64| {
        let md = fs::read_to_string(&path).unwrap();
        let line = md
            .lines()
            .find(|l| l.contains(&format!("#hn-{id} ")))
            .unwrap();
        fs::write(&path, md.replace(line, &line.replace("[x]", "[ ]"))).unwrap();
    };
    untick(1);
    let watcher = Store::open(&cfg.db_path()).unwrap();
    thread::scope(|s| {
        let pass = s.spawn(|| {
            let store = Store::open(&cfg.db_path()).unwrap();
            reconcile_saved_bookmarks_file(&store, &cfg, &mut SelfWriteGuard::new()).unwrap()
        });
        // Story 1 is gone from the database: the file was read and the ledger is being drawn.
        while watcher.get_story(1).unwrap().unwrap().bookmarked {
            thread::yield_now();
        }
        untick(2);
        assert!(pass.join().unwrap());
    });
    let md = fs::read_to_string(&path).unwrap();
    assert!(!md.contains("#hn-1 ") && !md.contains("#hn-2 "));
    assert!(md.contains("#hn-3 "));
    assert!(!watcher.get_story(2).unwrap().unwrap().bookmarked);
}

#[test]
fn v121_https_requests_use_the_http_proxy_from_the_environment() {
    use std::io::Read;
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", proxy.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let (mut conn, _) = proxy.accept().unwrap();
        let mut buf = [0u8; 512];
        let n = conn.read(&mut buf).unwrap();
        String::from_utf8_lossy(&buf[..n]).to_string()
    });
    let tmp = TempDir::new().unwrap();
    let cfg_path = write_cli_config(&tmp, "https://zeli.invalid", 0);
    let _ = std::process::Command::new(env!("CARGO_BIN_EXE_pressrun"))
        .arg("--config")
        .arg(&cfg_path)
        .arg("sync")
        .env_clear()
        .env("HOME", tmp.path())
        // The usual pair of settings: the SOCKS address cannot be used and must not win.
        .env("ALL_PROXY", "socks5://127.0.0.1:9")
        .env("HTTPS_PROXY", &url)
        .output()
        .unwrap();
    // Unblocks the listener if nothing came through the proxy.
    let _ = std::net::TcpStream::connect(&url[7..]).map(|mut c| c.write_all(b"none"));
    assert!(handle
        .join()
        .unwrap()
        .starts_with("CONNECT zeli.invalid:443"));
}

#[test]
fn v121_stray_backticks_do_not_hide_a_tag() {
    use pressrun::briefing::escape_html_tags;
    for (raw, escaped) in [
        (
            "a ` b\n\n<textarea>\n\nc ` d",
            "a ` b\n\n\\<textarea>\n\nc ` d",
        ),
        ("> a ` b\n>\n> <pre> ` d", "> a ` b\n>\n> \\<pre> ` d"),
        ("`one\n<b>` line", "`one\n<b>` line"),
        ("```\n<div>\n\n<p>\n```", "```\n<div>\n\n<p>\n```"),
    ] {
        assert_eq!(escape_html_tags(raw), escaped);
    }
}

#[test]
fn v121_a_tick_made_while_pressrun_starts_is_not_missed() {
    let tmp = TempDir::new().unwrap();
    let (addr, handle) = spawn_route_server(vec![(
        "/digest/latest.md".into(),
        digest_md(&days_ago(0), &[41]),
    )]);
    let cfg_path = write_cli_config(&tmp, &addr, 0);
    let cfg = AppConfig::load(Some(&cfg_path)).unwrap();
    let today = cfg.today_md_path();
    // Ticks once, the moment today.md appears, while pressrun is still finishing its first sync.
    let ticker = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if today.exists() {
                toggle(&today, 41, " ", "x");
                return;
            }
            thread::yield_now();
        }
    });
    let started = Instant::now();
    let saved = || fs::read_to_string(cfg.saved_md_path()).is_ok_and(|s| s.contains("#hn-41"));
    let log = run_bare_until(&tmp, &cfg_path, || {
        saved() || started.elapsed() > Duration::from_secs(8)
    });
    ticker.join().unwrap();
    assert!(saved(), "{log}");
    handle.join().unwrap();
}

/// Story pages take `delay` to arrive. Returns how many were in flight at once at most, and whether
/// `saved_md` already listed each story when it was asked for.
fn spawn_slow_story_server(
    ids: Vec<i64>,
    saved_md: PathBuf,
    delay: Duration,
) -> (String, thread::JoinHandle<(usize, bool)>) {
    let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
    let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
    let handle = thread::spawn(move || {
        let (in_flight, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let mut saved_first = true;
        thread::scope(|scope| {
            while let Ok(Some(req)) = server.recv_timeout(Duration::from_secs(3)) {
                let (in_flight, most) = (&in_flight, &most);
                if req.url().starts_with("/digest/latest.md") {
                    let _ = req.respond(Response::from_string(digest_md(&days_ago(0), &ids)));
                    continue;
                }
                if !req.url().contains("/story/") {
                    let _ = req.respond(Response::from_string("no").with_status_code(404));
                    continue;
                }
                let saved = fs::read_to_string(&saved_md).unwrap_or_default();
                saved_first &= ids
                    .iter()
                    .filter(|id| req.url().contains(&format!("/{id}.md")))
                    .all(|id| saved.contains(&format!("#hn-{id}")));
                most.fetch_max(
                    in_flight.fetch_add(1, Ordering::SeqCst) + 1,
                    Ordering::SeqCst,
                );
                scope.spawn(move || {
                    thread::sleep(delay);
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    let _ = req.respond(Response::from_string("no").with_status_code(404));
                });
            }
        });
        (most.into_inner(), saved_first)
    });
    (addr, handle)
}

fn tick_all(path: &Path, ids: &[i64]) {
    let mut md = fs::read_to_string(path).unwrap();
    for id in ids {
        md = md.replace(
            &format!("- [ ] 展开社区高赞长评 #hn-{id}\n"),
            &format!("- [x] 展开社区高赞长评 #hn-{id}\n"),
        );
    }
    fs::write(path, md).unwrap();
}

#[test]
fn v122_several_ticks_are_saved_first_and_fetched_together() {
    let tmp = TempDir::new().unwrap();
    let ids: Vec<i64> = (41..49).collect();
    let saved_md = test_config(&tmp, "http://127.0.0.1:9").saved_md_path();
    let (addr, handle) =
        spawn_slow_story_server(ids.clone(), saved_md.clone(), Duration::from_millis(300));
    let mut cfg = test_config(&tmp, &addr);
    cfg.algolia_fallback = false;
    let store = Store::open(&cfg.db_path()).unwrap();
    let client = ZeliClient::new(&cfg).unwrap();
    let mut guard = SelfWriteGuard::new();
    let today = days_ago(0);
    client.sync_day(&store, &cfg, None, false).unwrap();
    let stories = store.list_stories_for_date(&today).unwrap();
    let md = render_briefing_markdown(&today, &stories, &cfg.triage, &cfg.base_url);
    fs::create_dir_all(&cfg.briefings_dir).unwrap();
    fs::write(cfg.today_md_path(), md).unwrap();
    tick_all(&cfg.today_md_path(), &ids[..1]);
    // The others are ticked while the first one is being downloaded.
    let (path, others) = (cfg.today_md_path(), ids[1..].to_vec());
    let ticker = thread::spawn(move || {
        thread::sleep(Duration::from_millis(150));
        tick_all(&path, &others);
    });
    reconcile_briefing_file(
        &store,
        Some(&client),
        &cfg,
        &today,
        &cfg.today_md_path(),
        &mut guard,
    )
    .unwrap();
    ticker.join().unwrap();
    let (most, saved_first) = handle.join().unwrap();
    assert!((2..=4).contains(&most), "{most} requests at once");
    assert!(saved_first, "saved.md waited for the network");
}

#[test]
fn v122_ctrl_c_starts_no_further_downloads() {
    let tmp = TempDir::new().unwrap();
    let ids: Vec<i64> = (41..49).collect();
    let cfg_path = write_cli_config(&tmp, "http://127.0.0.1:9", 0);
    let cfg = AppConfig::load(Some(&cfg_path)).unwrap();
    let (addr, _) =
        spawn_slow_story_server(ids.clone(), cfg.saved_md_path(), Duration::from_secs(2));
    let toml = fs::read_to_string(&cfg_path)
        .unwrap()
        .replace("http://127.0.0.1:9", &addr);
    fs::write(&cfg_path, toml).unwrap();

    let mut ticked = false;
    let mut saved_at = None;
    let log = run_bare_until(&tmp, &cfg_path, || {
        if !ticked && cfg.today_md_path().exists() {
            tick_all(&cfg.today_md_path(), &ids);
            ticked = true;
        }
        if saved_at.is_none() && cfg.saved_md_path().exists() {
            // The first four downloads are under way; the other four would take two more seconds.
            thread::sleep(Duration::from_millis(500));
            saved_at = Some(Instant::now());
        }
        saved_at.is_some()
    });
    let waited = saved_at.expect(&log).elapsed();
    assert!(
        waited < Duration::from_secs(3),
        "exit took {waited:?}: {log}"
    );
}

#[test]
fn v122_a_slow_algolia_does_not_hold_up_ticks() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
    // Zeli has no story page yet; Algolia accepts requests and never answers.
    let _server = thread::spawn(move || {
        let mut held = Vec::new();
        while let Ok(req) = server.recv() {
            if req.url().contains("/items/") {
                held.push(req);
            } else {
                let _ = req.respond(Response::from_string("no").with_status_code(404));
            }
        }
    });
    let tmp = TempDir::new().unwrap();
    let mut cfg = test_config(&tmp, &addr);
    cfg.algolia_fallback = true;
    cfg.algolia_base_url = addr.clone();
    cfg.sync_timeout_ms = 15_000;
    let store = Store::open(&cfg.db_path()).unwrap();
    let (day, archive) = seed_edition(&cfg, &store, 1, 71..=80);
    for id in 71..=80 {
        toggle(&archive, id, " ", "x");
    }
    let client = ZeliClient::new(&cfg).unwrap();
    let mut guard = SelfWriteGuard::new();
    let started = Instant::now();
    reconcile_briefing_file(&store, Some(&client), &cfg, &day, &archive, &mut guard).unwrap();
    let waited = started.elapsed();
    assert!(waited < Duration::from_secs(8), "{waited:?}");
    let md = fs::read_to_string(&archive).unwrap();
    assert_eq!(md.matches("尚未取到该帖的 Zeli 详情页").count(), 10, "{md}");
}
