use std::fs::{self, OpenOptions};
use std::io::{Cursor, Write};
use std::path::PathBuf;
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
use pressrun::briefing::{
    atomic_write_if_changed, ensure_buckets_pinned, ingest_briefing_checkboxes_only,
    load_morning_carryover, reconcile_briefing_file, reconcile_saved_bookmarks_file,
    render_briefing_full, render_briefing_markdown, render_briefing_with_carryover, SelfWriteGuard,
    WriteOutcome,
};
use pressrun::client::ZeliClient;
use pressrun::config::{AppConfig, DEFAULT_LAUNCHD_LABEL};
use pressrun::daemon::{
    enable_fd_append_mode, is_relevant_briefing_event, probe_active_daemon_pid,
    rotate_logs_if_needed, DaemonLock, SyncScheduler,
};
use pressrun::db::{is_story_mature, HydrationState, Store};
use pressrun::launchd::{render_launchd_plist, LaunchdSpec};
use pressrun::mcp::{build_skeptic_audit_report, read_next_rpc_frame, serve_mcp_stdio};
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
        user_agent: "pressrun-test/0.4.0 (+local-suite)".to_string(),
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
    let mut store = Store::open(&cfg.db_path()).unwrap();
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
    let mut store = Store::open(&cfg.db_path()).unwrap();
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
    let mut store = Store::open(&cfg.db_path()).unwrap();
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
    let mut store = Store::open(&cfg.db_path()).unwrap();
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
    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", server.server_addr().to_ip().unwrap());

    let handle = thread::spawn(move || {
        if let Ok(req) = server.recv() {
            let _ = req.respond(Response::from_string(story_fixture));
        }
    });

    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, &addr);
    let mut store = Store::open(&cfg.db_path()).unwrap();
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
    let papers = parse_daily_papers_json(&fixture_str("daily_papers_zh.json")).unwrap();
    store.ingest_papers(&today, &papers, now_ts).unwrap();

    let requests = [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2024-11-05" } }),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "hn_skeptic_audit", "arguments": { "subject": "scottaaronson", "days": 30 } } }),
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
    assert_eq!(lines[0]["result"]["serverInfo"]["version"], "0.4.0");
    assert!(lines[2]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("nickysielicki"));
    assert!(lines[3]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Real2SimLab"));
    assert!(lines[4]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("零匹配"));

    handle.join().unwrap();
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
    let mut store = Store::open(&cfg.db_path()).unwrap();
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
    let mut store = Store::open(&cfg.db_path()).unwrap();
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
fn mcp_content_length_header_framing_and_parallel_hydration_latency() {
    let story_fixture = fixture_str("story_external_50646108.md");
    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", server.server_addr().to_ip().unwrap());

    let handle = thread::spawn(move || {
        let mut workers = Vec::new();
        for _ in 0..3 {
            if let Ok(req) = server.recv() {
                let body = story_fixture.clone();
                workers.push(thread::spawn(move || {
                    thread::sleep(Duration::from_millis(250));
                    let _ = req.respond(Response::from_string(body));
                }));
            }
        }
        for w in workers {
            let _ = w.join();
        }
    });

    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, &addr);
    let mut store = Store::open(&cfg.db_path()).unwrap();
    let client = ZeliClient::new(&cfg).unwrap();
    let today = Utc::now().format("%Y-%m-%d").to_string();
    let now_ts = Utc::now().timestamp();

    let entries: Vec<DigestEntry> = (0..3)
        .map(|i| DigestEntry {
            id: 700_000 + i,
            rank: (i + 1) as u32,
            title: format!("ParallelLib 并发测试报告 #{i}"),
            score: 100,
            comments_count: 80,
            orig_url: Some("https://parallellib.dev".into()),
            orig_domain: Some("parallellib.dev".into()),
            summary: "测试并发水合延迟。".into(),
        })
        .collect();
    store
        .ingest_digest_entries(&today, "zh", &entries, 1, now_ts)
        .unwrap();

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

    let start = Instant::now();
    serve_mcp_stdio(
        Cursor::new(framed_input.into_bytes()),
        &mut out_buf,
        &store,
        Some(&client),
        &cfg,
    )
    .unwrap();
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_millis(680),
        "3×250ms endpoints should run concurrently in <680ms, took {elapsed:?}"
    );

    let out_str = String::from_utf8(out_buf).unwrap();
    assert!(
        out_str.starts_with("Content-Length: "),
        "Server must reply with Content-Length framing when client used Content-Length"
    );
    let (_, body_part) = out_str.split_once("\r\n\r\n").unwrap();
    let parsed: Value = serde_json::from_str(body_part).unwrap();
    assert_eq!(parsed["id"], 42);

    handle.join().unwrap();
}

#[test]
fn algolia_long_tail_fallback_and_second_level_rebuttal_enrichment() {
    let story_fixture = fixture_str("story_external_50646108.md");
    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", server.server_addr().to_ip().unwrap());

    let handle = thread::spawn(move || {
        for _ in 0..4 {
            let Ok(req) = server.recv() else { break };
            let url = req.url().to_string();
            if url == "/zh/story/50646108.md" {
                let _ = req.respond(Response::from_string(story_fixture.clone()));
            } else if url == "/api/v1/items/50651547" {
                let payload = json!({
                    "id": 50651547,
                    "author": "nickysielicki",
                    "text": "Top comment",
                    "children": [{
                        "id": 50652001,
                        "author": "maintainer_alice",
                        "text": "<p>Clarification from the paper authors: our benchmark controlled for token budget &amp; seed variance.</p>",
                        "children": []
                    }]
                });
                let _ = req.respond(Response::from_string(payload.to_string()));
            } else if url.starts_with("/api/v1/search?query=niche-crate-xyz&tags=story") {
                let payload = json!({
                    "hits": [{
                        "objectID": "49000123",
                        "title": "Show HN: niche-crate-xyz – zero-copy S3 framing",
                        "url": "https://github.com/example/niche-crate-xyz",
                        "points": 19,
                        "num_comments": 7,
                        "created_at": "2026-11-20T10:00:00Z"
                    }]
                });
                let _ = req.respond(Response::from_string(payload.to_string()));
            } else if url == "/api/v1/items/49000123" {
                let payload = json!({
                    "id": 49000123,
                    "children": [{
                        "id": 49000200,
                        "author": "prod_user",
                        "text": "<p>Watch out for 64KiB chunk boundary panics on v0.1.</p>",
                        "children": [{
                            "id": 49000205,
                            "author": "crate_author",
                            "text": "<p>Fixed in v0.1.2 with property tests!</p>",
                            "children": []
                        }]
                    }]
                });
                let _ = req.respond(Response::from_string(payload.to_string()));
            } else {
                let _ = req.respond(Response::empty(StatusCode(404)));
            }
        }
    });

    let tmp = TempDir::new().unwrap();
    let mut cfg = test_config(&tmp, &addr);
    cfg.algolia_fallback = true;
    let mut store = Store::open(&cfg.db_path()).unwrap();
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

    let report_rebuttal =
        build_skeptic_audit_report(&store, Some(&client), &cfg, "scottaaronson", 30).unwrap();
    assert!(report_rebuttal.contains("二楼回应/补充 · maintainer_alice"));
    assert!(report_rebuttal.contains("token budget & seed variance"));

    // Second call in `--offline` mode (`client = None`) MUST still render the SQLite-cached rebuttal!
    let report_rebuttal_offline =
        build_skeptic_audit_report(&store, None, &cfg, "scottaaronson", 30).unwrap();
    assert!(
        report_rebuttal_offline.contains("二楼回应/补充 · maintainer_alice"),
        "2nd-level rebuttal must persist in SQLite for offline & zero-RTT reuse"
    );

    let report_longtail =
        build_skeptic_audit_report(&store, Some(&client), &cfg, "niche-crate-xyz", 30).unwrap();
    assert!(report_longtail.contains("HN Algolia"));
    assert!(report_longtail.contains("niche-crate-xyz"));
    assert!(report_longtail.contains("prod_user"));
    assert!(report_longtail.contains("二楼回应 · crate_author"));

    handle.join().unwrap();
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
    let mut store = Store::open(&cfg.db_path()).unwrap();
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
    let mut store = Store::open(&cfg.db_path()).unwrap();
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

    // 2. Zero `tags=story` hits automatically triggers `tags=comment` (`Ask HN` comment postmortems)
    // and caches the bundle in SQLite for `--offline` replay!
    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", server.server_addr().to_ip().unwrap());

    let handle = thread::spawn(move || {
        for _ in 0..2 {
            let Ok(req) = server.recv() else { break };
            let url = req.url().to_string();
            if url.contains("tags=story") {
                let _ = req.respond(Response::from_string(json!({ "hits": [] }).to_string()));
            } else if url.contains("tags=comment") {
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
    let mut store = Store::open(&cfg.db_path()).unwrap();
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
fn r2_algolia_repeat_and_offline_queries_never_fabricate_zeli_urls_or_drop_multi_rebuttals() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", server.server_addr().to_ip().unwrap());

    let handle = thread::spawn(move || {
        for _ in 0..2 {
            let Ok(req) = server.recv() else { break };
            let url = req.url().to_string();
            if url.contains("tags=story") {
                let payload = json!({
                    "hits": [{
                        "objectID": "48000111",
                        "title": "Show HN: niche-multi-reb – deterministic WAL",
                        "url": "https://github.com/example/niche-multi-reb",
                        "points": 28,
                        "num_comments": 9,
                        "created_at": "2026-11-21T12:00:00Z"
                    }]
                });
                let _ = req.respond(Response::from_string(payload.to_string()));
            } else if url == "/api/v1/items/48000111" {
                let payload = json!({
                    "id": 48000111,
                    "children": [
                        {
                            "id": 48000201,
                            "author": "reviewer_a",
                            "text": "<p>First critique about CRC32 framing.</p>",
                            "children": [{
                                "id": 48000202,
                                "author": "reply_one_author",
                                "text": "<p>Switched to CRC32C hardware intrinsics in v0.2!</p>",
                                "children": []
                            }]
                        },
                        {
                            "id": 48000301,
                            "author": "reviewer_b",
                            "text": "<p>Second critique about mmap page faults.</p>",
                            "children": [{
                                "id": 48000302,
                                "author": "reply_two_author",
                                "text": "<p>Added pread fallback flag --no-mmap for network mounts.</p>",
                                "children": []
                            }]
                        }
                    ]
                });
                let _ = req.respond(Response::from_string(payload.to_string()));
            }
        }
    });

    let tmp = TempDir::new().unwrap();
    let mut cfg = test_config(&tmp, &addr);
    cfg.algolia_fallback = true;
    let store = Store::open(&cfg.db_path()).unwrap();
    let client = ZeliClient::new(&cfg).unwrap();

    let first_report =
        build_skeptic_audit_report(&store, Some(&client), &cfg, "niche-multi-reb", 60).unwrap();
    handle.join().unwrap();

    // Second call (online within 1h cache TTL) and third call (`--offline`) must NOT hit `stories_fts`,
    // must NOT fabricate `/zh/story/48000111`, and must preserve BOTH `reply_one_author` and `reply_two_author`!
    let second_report =
        build_skeptic_audit_report(&store, Some(&client), &cfg, "niche-multi-reb", 60).unwrap();
    let offline_report =
        build_skeptic_audit_report(&store, None, &cfg, "niche-multi-reb", 60).unwrap();

    for rep in [&first_report, &second_report, &offline_report] {
        assert!(
            !rep.contains("/zh/story/48000111"),
            "Must never fabricate 404 Zeli mirror URLs for Algolia-only hits: {rep}"
        );
        assert!(rep.contains("Hacker News Algolia API"));
        assert!(rep.contains("reply_one_author"));
        assert!(rep.contains("reply_two_author"));
    }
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
    let mut store = Store::open(&cfg.db_path()).unwrap();
    let client = ZeliClient::new(&cfg).unwrap();
    let mut guard = SelfWriteGuard::new();
    let date = "2026-11-27";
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
    assert!(interim_md.contains("后续刷新将自动补齐"));
    assert!(guard.is_self_write(&today_path, &interim_md));

    // Scheduled background refresh runs WITHOUT user touching `today.md` again:
    let newly_ready =
        pressrun::briefing::hydrate_pending_checked_stories(&store, &client, &cfg).unwrap();
    assert_eq!(newly_ready, 1);

    let refreshed_stories = ensure_buckets_pinned(&store, date, &cfg.triage).unwrap();
    let final_md = render_briefing_markdown(date, &refreshed_stories, &cfg.triage, &cfg.base_url);
    assert!(final_md.contains("storage_vet"));
    assert!(!final_md.contains("后续刷新将自动补齐"));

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
    assert!(client.sync_day(&mut store, &cfg_live, None, false).is_err());
    // Attempt 2 (retry): EN skips (already polled), ZH succeeds -> MUST join `slot = 1`!
    let resolved = client.sync_day(&mut store, &cfg_live, None, false).unwrap();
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
    let mut store = Store::open(&cfg.db_path()).unwrap();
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
