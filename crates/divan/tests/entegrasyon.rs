//! Faz 6–8: webhook, e-posta, Jira, triage, self-healing uçları (sahte Jira / GitLab ile)
mod util;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use util::*;

const Q: &str = "project_id=55&project_path=ekip%2Fjavafx&branch=main&pipeline_id=9001";

fn pipeline_hook(status: &str, source: &str) -> Value {
    json!({
        "object_kind": "pipeline",
        "object_attributes": { "id": 9001, "ref": "main", "status": status, "source": source, "url": "https://gitlab.sirket/ekip/javafx/-/pipelines/9001" },
        "project": { "id": 55, "path_with_namespace": "ekip/javafx", "web_url": "https://gitlab.sirket/ekip/javafx" }
    })
}

async fn hook(app: &TestApp, token: &str, v: Value) -> StatusCode {
    app.send(
        axum::http::Request::post("/api/gitlab/webhook")
            .header("x-gitlab-token", token)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(v.to_string()))
            .unwrap(),
    )
    .await
    .status()
}

#[tokio::test]
async fn test_sw_9_3_webhook_wrong_token_rejected() {
    let app = app();
    assert_eq!(
        hook(&app, "yanlis", pipeline_hook("running", "push")).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(hook(&app, "", pipeline_hook("running", "push")).await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        hook(&app, "test-webhook-token", pipeline_hook("running", "push")).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn test_sw_3_6_pipeline_status_on_dashboard() {
    let app = app();
    hook(&app, "test-webhook-token", pipeline_hook("pending", "schedule")).await;
    let (_, d) = app.get("/panel").await;
    assert!(d.contains("Pipeline'lar") && d.contains("#9001") && d.contains("kuyrukta"));
    hook(&app, "test-webhook-token", pipeline_hook("running", "schedule")).await;
    let (_, d) = app.get("/panel").await;
    assert!(d.contains("çalışıyor"));
    assert!(log_lines("webhook alındı").iter().any(|l| l["durum"] == "running"));
}

#[tokio::test]
async fn test_sw_5_3_nightly_summary_email_once_per_pipeline_dry_run() {
    let app = app_with(|c| c.mail_to = vec!["ekip@sirket.local".into()]);
    upload_sample(&app, Q).await;
    for _ in 0..3 {
        hook(&app, "test-webhook-token", pipeline_hook("failed", "schedule")).await;
    }
    let outbox: Vec<_> = std::fs::read_dir(app.state.paths.outbox_dir()).unwrap().collect();
    assert_eq!(outbox.len(), 1, "pipeline başına tek e-posta");
    let mail = std::fs::read_to_string(outbox[0].as_ref().unwrap().path()).unwrap();
    assert!(mail.contains("Geçen: 4") && mail.contains("Kalan: 2"));
    assert!(mail.contains("http://divan.test/runs/1"));
    assert!(mail.contains("Açılan MR'lar"));
    // push pipeline'ı e-posta göndermez
    let n: i64 = app
        .state
        .db
        .read(|c| Ok(c.query_row("SELECT COUNT(*) FROM emails", [], |r| r.get(0))?))
        .await
        .unwrap();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn test_sw_5_3_smtp_send_when_not_dry_run() {
    // sahte SMTP sunucusu
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let got = Arc::new(Mutex::new(String::new()));
    let g2 = got.clone();
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader, Write};
        let (s, _) = l.accept().unwrap();
        let mut w = s.try_clone().unwrap();
        let mut r = BufReader::new(s);
        w.write_all(b"220 hazir\r\n").unwrap();
        let mut data = false;
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap() == 0 {
                break;
            }
            g2.lock().unwrap().push_str(&line);
            if data {
                if line == ".\r\n" {
                    data = false;
                    w.write_all(b"250 tamam\r\n").unwrap();
                }
                continue;
            }
            if line.starts_with("DATA") {
                data = true;
                w.write_all(b"354 devam\r\n").unwrap();
            } else if line.starts_with("QUIT") {
                break;
            } else {
                w.write_all(b"250 tamam\r\n").unwrap();
            }
        }
    });
    let app = app_with(move |c| {
        c.dry_run = false;
        c.smtp_host = Some("127.0.0.1".into());
        c.smtp_port = port;
        c.mail_to = vec!["ekip@sirket.local".into()];
    });
    upload_sample(&app, Q).await;
    hook(&app, "test-webhook-token", pipeline_hook("success", "schedule")).await;
    std::thread::sleep(std::time::Duration::from_millis(200));
    let s = got.lock().unwrap().clone();
    assert!(s.contains("RCPT TO:<ekip@sirket.local>"));
    assert!(s.contains("Geçen: 4"));
}

// --- Sahte Jira -------------------------------------------------------------------------------

#[derive(Default)]
struct JiraLog {
    created: Vec<Value>,
    attachments: Vec<String>,
    /// eklenen dosyaların adları (multipart filename)
    ek_adlari: Vec<String>,
    searches: Vec<String>,
    reject_labels: bool,
    search_hit: Option<String>,
    auth: Vec<String>,
    /// bu alan yoksa Jira 400 döner (zorunlu özel alan benzetimi)
    require_field: Option<String>,
    /// Jira Cloud benzetimi: eski arama ucu kaldırılmış
    cloud: bool,
    /// Jira Cloud benzetimi: geçersiz token anonim sayılır, bug açma "proje yok" diye reddedilir
    token_invalid: bool,
}

type JL = Arc<Mutex<JiraLog>>;

async fn fake_jira(log: JL) -> String {
    async fn create(State(l): State<JL>, headers: HeaderMap, Json(v): Json<Value>) -> (StatusCode, Json<Value>) {
        let mut g = l.lock().unwrap();
        g.auth.push(
            headers
                .get("authorization")
                .map(|h| h.to_str().unwrap().to_string())
                .unwrap_or_default(),
        );
        if g.token_invalid {
            return (
                StatusCode::BAD_REQUEST,
                Json(
                    json!({ "errorMessages": [], "errors": { "project": "The target project doesn't exist or you don't have permission to create issues in it." } }),
                ),
            );
        }
        if g.reject_labels && v["fields"].get("labels").is_some() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "errors": { "labels": "Field 'labels' cannot be set." } })),
            );
        }
        if let Some(f) = g.require_field.clone() {
            if v["fields"].get(&f).is_none() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "errorMessages": [], "errors": { f: "Faz is required." } })),
                );
            }
        }
        g.created.push(v);
        let key = format!("BUG-{}", g.created.len());
        (StatusCode::CREATED, Json(json!({ "key": key })))
    }
    async fn attach(State(l): State<JL>, Path(k): Path<String>, body: axum::body::Bytes) -> Json<Value> {
        let govde = String::from_utf8_lossy(&body);
        let ad = govde
            .split("filename=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .unwrap_or("")
            .to_string();
        let mut g = l.lock().unwrap();
        g.attachments.push(k);
        g.ek_adlari.push(ad);
        Json(json!([]))
    }
    async fn search(State(l): State<JL>, axum::extract::RawQuery(q): axum::extract::RawQuery) -> Json<Value> {
        let mut g = l.lock().unwrap();
        g.searches.push(urlencoding::decode(&q.unwrap_or_default()).unwrap().into_owned());
        match &g.search_hit {
            Some(k) => Json(json!({ "issues": [{ "key": k }] })),
            None => Json(json!({ "issues": [] })),
        }
    }
    /// Jira Cloud: eski arama 410 döner.
    async fn search_old(state: State<JL>, q: axum::extract::RawQuery) -> axum::response::Response {
        use axum::response::IntoResponse;
        if state.0.lock().unwrap().cloud {
            return StatusCode::GONE.into_response();
        }
        search(state, q).await.into_response()
    }
    async fn myself(State(l): State<JL>) -> StatusCode {
        if l.lock().unwrap().token_invalid {
            StatusCode::UNAUTHORIZED
        } else {
            StatusCode::OK
        }
    }
    /// STAJ-5xx var; gerisi 404
    async fn issue_get(Path(k): Path<String>) -> (StatusCode, Json<Value>) {
        if k.starts_with("STAJ-5") {
            (
                StatusCode::OK,
                Json(
                    json!({ "key": k, "fields": { "summary": "Elle bağlanan bug", "status": { "name": "Açık", "statusCategory": { "key": "new" } }, "issuetype": { "name": "Bug" } } }),
                ),
            )
        } else {
            (StatusCode::NOT_FOUND, Json(json!({ "errorMessages": ["Issue Does Not Exist"] })))
        }
    }
    async fn issuetypes() -> Json<Value> {
        Json(json!({ "values": [{ "id": "10004", "name": "Bug" }, { "id": "10001", "name": "Task" }] }))
    }
    async fn fields(Path((_p, t)): Path<(String, String)>) -> Json<Value> {
        assert_eq!(t, "10004");
        Json(json!({ "values": [
            { "fieldId": "summary", "name": "Summary", "required": true, "schema": { "type": "string" } },
            { "fieldId": "customfield_10200", "name": "Faz", "required": true, "hasDefaultValue": false,
              "schema": { "type": "option", "custom": "com.atlassian.jira.plugin.system.customfieldtypes:select" },
              "allowedValues": [{ "id": "10300", "value": "Yazılım" }, { "id": "10301", "value": "Sistem" }] },
            { "fieldId": "priority", "name": "Priority", "required": true, "hasDefaultValue": true,
              "schema": { "type": "priority" }, "allowedValues": [{ "id": "2", "name": "Critical" }, { "id": "3", "name": "Major" }] },
            { "fieldId": "components", "name": "Component/s", "required": false,
              "schema": { "type": "array", "items": "component" }, "allowedValues": [{ "id": "500", "name": "UI" }, { "id": "501", "name": "Giriş" }] }
        ] }))
    }
    spawn_fake(
        Router::new()
            .route("/rest/api/2/issue/createmeta/{p}/issuetypes", get(issuetypes))
            .route("/rest/api/2/issue/createmeta/{p}/issuetypes/{t}", get(fields))
            .route("/rest/api/2/issue", post(create))
            .route("/rest/api/2/myself", get(myself))
            .route("/rest/api/2/issue/{key}/attachments", post(attach))
            .route("/rest/api/2/issue/{key}", get(issue_get))
            .route("/rest/api/2/search", get(search_old))
            .route("/rest/api/2/search/jql", get(search))
            .with_state(log),
    )
    .await
}

fn jira_cfg(url: String, mode: divan::config::JiraMode) -> impl FnOnce(&mut divan::Config) {
    move |c| {
        c.jira_url = Some(url);
        c.jira_token = Some(divan::config::Secret::new("jira-gizli-pat"));
        c.jira_project = Some("STAJ".into());
        c.jira_mode = mode;
    }
}

/// Yalnızca "Yanlış şifrede özel mesaj" kalan, Jira tag'siz örnek.
fn zip_without_jira_tag() -> Vec<u8> {
    let tmp = tempfile::tempdir().unwrap();
    for e in std::fs::read_dir(sample_dir()).unwrap() {
        let p = e.unwrap().path();
        let n = p.file_name().unwrap().to_string_lossy().to_string();
        let mut data = std::fs::read(&p).unwrap();
        if n.ends_with("-result.json") {
            let mut v: Value = serde_json::from_slice(&data).unwrap();
            v["labels"] = Value::Array(
                v["labels"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|l| l["value"] != "JIRA-STAJ-42")
                    .cloned()
                    .collect(),
            );
            data = v.to_string().into_bytes();
        }
        std::fs::write(tmp.path().join(&n), data).unwrap();
    }
    zip_dir(tmp.path())
}

/// Gerçek örnek, bir sonucu JUnit testine çevrilmiş: `gherkin_uri` yok, `framework` junit-platform
/// (aynı `mvn test`te koşan JUnit testi Allure JUnit eklentisiyle böyle gelir).
fn zip_with_junit_result(name: &str) -> Vec<u8> {
    let tmp = tempfile::tempdir().unwrap();
    for e in std::fs::read_dir(sample_dir()).unwrap() {
        let p = e.unwrap().path();
        let n = p.file_name().unwrap().to_string_lossy().to_string();
        let mut data = std::fs::read(&p).unwrap();
        if n.ends_with("-result.json") {
            let mut v: Value = serde_json::from_slice(&data).unwrap();
            if v["name"] == name {
                let labels: Vec<Value> = v["labels"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|l| l["name"] != "gherkin_uri")
                    .map(|l| {
                        if l["name"] == "framework" {
                            json!({ "name": "framework", "value": "junit-platform" })
                        } else {
                            l.clone()
                        }
                    })
                    .collect();
                v["labels"] = Value::Array(labels);
                data = v.to_string().into_bytes();
            }
        }
        std::fs::write(tmp.path().join(&n), data).unwrap();
    }
    zip_dir(tmp.path())
}

#[tokio::test]
async fn test_sw_7_1_cucumber_disi_test_degerlendirme_ve_fix_disi() {
    let app = app();
    let id = upload_zip(&app, zip_with_junit_result("Şifremi unuttum bağlantısı")).await;
    let r = app
        .send(
            axum::http::Request::get(format!("/api/ci/runs/{id}/fix-candidates"))
                .header("authorization", format!("Bearer {CI_TOKEN}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await;
    let list: Value = serde_json::from_str(&body_string(r).await).unwrap();
    let hedef = |ad: &str| {
        list.as_array().unwrap().iter().find(|c| c["name"] == ad).unwrap()["target"]
            .as_str()
            .unwrap()
            .to_string()
    };
    // değiştirilmemiş hâli kural kararıyla "opencode" hedefi alır (test_sw_4_5_* içinde doğrulanıyor)
    assert_eq!(hedef("Şifremi unuttum bağlantısı"), "atla", "feature dosyası yok: ajan dışı");
}

async fn upload_zip(app: &TestApp, zip: Vec<u8>) -> i64 {
    let (st, b) = app.ci_post(&format!("/api/ci/runs?{Q}"), "application/zip", zip).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    serde_json::from_str::<Value>(&b).unwrap()["run_id"].as_i64().unwrap()
}

#[tokio::test]
async fn test_sw_6_1_bug_has_doors_in_description_not_label_and_screenshot() {
    let log: JL = Default::default();
    let url = fake_jira(log.clone()).await;
    let app = app_with(jira_cfg(url, divan::config::JiraMode::Off));
    let id = upload_sample(&app, Q).await;
    let sid = scenario_id(&run_json(&app, id).await, "Yanlış şifrede özel mesaj");
    let r = post_form(&app, &format!("/admin/scenarios/{sid}/jira"), &app.admin_cookie(), "").await;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    let g = log.lock().unwrap();
    let f = &g.created[0]["fields"];
    assert_eq!(
        f["labels"],
        json!(["divan"]),
        "yalnızca eşleşme label'ı; gereksinim numarası label olmaz"
    );
    assert!(f["description"].as_str().unwrap().contains("DOORS-1003"));
    // yeni açılan bug'a ekran görüntüsü ve video
    assert_eq!(g.attachments, vec!["BUG-1", "BUG-1"], "ekran görüntüsü ve video issue'ya eklendi");
    assert!(
        g.ek_adlari[0].starts_with("ekran-") && g.ek_adlari[1].starts_with("video-"),
        "{:?}",
        g.ek_adlari
    );
    assert!(g.auth[0].starts_with("Bearer "));
}

#[tokio::test]
async fn test_sw_6_1_label_rejected_bug_still_created() {
    let log: JL = Default::default();
    log.lock().unwrap().reject_labels = true;
    let url = fake_jira(log.clone()).await;
    let app = app_with(jira_cfg(url, divan::config::JiraMode::Off));
    let id = upload_sample(&app, Q).await;
    let sid = scenario_id(&run_json(&app, id).await, "Yanlış şifrede özel mesaj");
    post_form(&app, &format!("/admin/scenarios/{sid}/jira"), &app.admin_cookie(), "").await;
    let g = log.lock().unwrap();
    assert_eq!(g.created.len(), 1);
    assert!(g.created[0]["fields"].get("labels").is_none());
    assert!(g.created[0]["fields"]["description"].as_str().unwrap().contains("DOORS-1003"));
}

#[tokio::test]
async fn test_sw_6_2_jira_cloud_search_uses_new_endpoint() {
    let log: JL = Default::default();
    {
        let mut g = log.lock().unwrap();
        g.cloud = true;
        g.search_hit = Some("STAJ-77".into());
    }
    let url = fake_jira(log.clone()).await;
    let app = app_with(jira_cfg(url, divan::config::JiraMode::Observe));
    let id = upload_zip(&app, zip_without_jira_tag()).await;
    settle().await;
    let sid = scenario_id(&run_json(&app, id).await, "Yanlış şifrede özel mesaj");
    let (_, page) = app.get(&format!("/scenarios/{sid}")).await;
    assert!(page.contains("STAJ-77"), "410 sonrası yeni uçla bağlandı");
    assert_eq!(log.lock().unwrap().searches.len(), 1);
}

#[tokio::test]
async fn test_sw_6_2_auto_match_after_upload() {
    let log: JL = Default::default();
    log.lock().unwrap().search_hit = Some("STAJ-77".into());
    let url = fake_jira(log.clone()).await;
    let app = app_with(jira_cfg(url, divan::config::JiraMode::Observe));
    // 1) tag ile bağlanır
    let id = upload_sample(&app, Q).await;
    settle().await;
    let sid = scenario_id(&run_json(&app, id).await, "Yanlış şifrede özel mesaj");
    let (_, page) = app.get(&format!("/scenarios/{sid}")).await;
    assert!(page.contains("STAJ-42") && page.contains(">tag<"));
    // 2) tag yoksa Jira'da açık bug aranır ve bağlanır, ekran görüntüsü eklenir
    let id2 = upload_zip(&app, zip_without_jira_tag()).await;
    settle().await;
    let sid2 = scenario_id(&run_json(&app, id2).await, "Yanlış şifrede özel mesaj");
    let (_, page) = app.get(&format!("/scenarios/{sid2}")).await;
    assert!(page.contains("STAJ-77"), "açık bug'a bağlandı");
    let g = log.lock().unwrap();
    assert!(
        !g.searches[0].contains("labels in"),
        "gereksinim label'ı aranmaz: {}",
        g.searches[0]
    );
    assert!(g.searches[0].contains("summary ~"));
    assert_eq!(g.attachments, vec!["STAJ-77"]);
    assert!(g.created.is_empty());
    drop(g);
    assert!(log_lines("Jira bug'ı eşleşti").iter().any(|l| l["issue"] == "STAJ-77"));
}

#[tokio::test]
async fn test_sw_6_2_elle_baglama_sonraki_kosumda_ayni_hataya_tasinir() {
    let log: JL = Default::default();
    let url = fake_jira(log.clone()).await;
    let app = app_with(jira_cfg(url, divan::config::JiraMode::Off));
    let id = upload_zip(&app, zip_without_jira_tag()).await;
    settle().await;
    let sid = scenario_id(&run_json(&app, id).await, "Yanlış şifrede özel mesaj");
    let ck = app.admin_cookie();
    let bagla = |a: &'static str| format!("anahtar={}", urlencoding::encode(a));
    let konum = |r: &axum::http::Response<axum::body::Body>| r.headers()["location"].to_str().unwrap().to_string();
    // yetkisiz istek reddedilir
    let r = post_form(&app, &format!("/admin/scenarios/{sid}/jira/bagla"), "", &bagla("STAJ-500")).await;
    assert_ne!(r.status(), StatusCode::SEE_OTHER);
    // biçim ve varlık denetimi
    let r = post_form(&app, &format!("/admin/scenarios/{sid}/jira/bagla"), &ck, &bagla("olmaz")).await;
    assert!(konum(&r).ends_with("notice=jira-gecersiz"));
    let r = post_form(&app, &format!("/admin/scenarios/{sid}/jira/bagla"), &ck, &bagla("STAJ-404")).await;
    assert!(konum(&r).ends_with("notice=jira-bulunamadi"));
    // küçük harf ve tarayıcı adresi de kabul edilir
    let r = post_form(
        &app,
        &format!("/admin/scenarios/{sid}/jira/bagla"),
        &ck,
        &bagla("https://jira.sirket/browse/staj-501"),
    )
    .await;
    assert!(konum(&r).ends_with("notice=jira-baglandi"));
    let (_, page) = app.get_admin(&format!("/scenarios/{sid}?notice=jira-baglandi")).await;
    assert!(page.contains("STAJ-501") && page.contains("Elle bağlanan bug") && page.contains(">elle"));
    assert!(page.contains("Issue bağlandı.") && page.contains("Bağı kaldır"));
    assert!(log_lines("Jira issue'suna elle bağlandı").iter().any(|l| l["issue"] == "STAJ-501"));
    // ertesi koşum: aynı hata → aynı issue'ya kendiliğinden bağlanır
    let id2 = upload_zip(&app, zip_without_jira_tag()).await;
    settle().await;
    let sid2 = scenario_id(&run_json(&app, id2).await, "Yanlış şifrede özel mesaj");
    let (_, page) = app.get(&format!("/scenarios/{sid2}")).await;
    assert!(
        page.contains("STAJ-501") && page.contains(">eslesme"),
        "aynı hata parmak iziyle taşındı"
    );
    // bağ kaldırılınca bir sonraki koşumda geri gelmez; eski koşumdaki bağ kalır
    let r = post_form(&app, &format!("/admin/scenarios/{sid2}/jira/kaldir"), &ck, "anahtar=STAJ-501").await;
    assert!(konum(&r).ends_with("notice=jira-kaldirildi"));
    let id3 = upload_zip(&app, zip_without_jira_tag()).await;
    settle().await;
    let sid3 = scenario_id(&run_json(&app, id3).await, "Yanlış şifrede özel mesaj");
    let (_, page) = app.get(&format!("/scenarios/{sid3}")).await;
    assert!(!page.contains("STAJ-501"), "kaldırılan bağ geri gelmedi");
    let (_, page) = app.get(&format!("/scenarios/{sid}")).await;
    assert!(page.contains("STAJ-501"), "geçmiş koşumda görünür");
}

#[tokio::test]
async fn test_sw_6_3_observe_mode_records_without_writing_to_jira() {
    let log: JL = Default::default();
    let url = fake_jira(log.clone()).await;
    let app = app_with(jira_cfg(url, divan::config::JiraMode::Observe));
    let id = upload_zip(&app, zip_without_jira_tag()).await;
    settle().await;
    assert!(log.lock().unwrap().created.is_empty(), "gözlem modunda Jira'ya yazılmaz");
    let n: i64 = app
        .state
        .db
        .read(move |c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM jira_actions WHERE run_id = ?1 AND action = 'acilacakti'",
                [id],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(n, 1, "kayıt tutulur");
    let (_, admin) = app.get_admin("/admin").await;
    assert!(admin.contains("acilacakti"));
    assert!(!log_lines("Jira bug taslağı hazırlandı").is_empty());
}

#[tokio::test]
async fn test_sw_6_3_live_mode_cap_dedup_and_retry_required() {
    let log: JL = Default::default();
    let url = fake_jira(log.clone()).await;
    let app = app_with(|c| {
        jira_cfg(url, divan::config::JiraMode::On)(c);
        c.jira_max_per_run = 1;
    });
    // aynı hata iki farklı senaryoda + biri retry'sız
    let tmp = tempfile::tempdir().unwrap();
    for e in std::fs::read_dir(sample_dir()).unwrap() {
        let p = e.unwrap().path();
        let n = p.file_name().unwrap().to_string_lossy().to_string();
        let mut data = std::fs::read(&p).unwrap();
        if n.ends_with("-result.json") {
            let mut v: Value = serde_json::from_slice(&data).unwrap();
            v["labels"] = Value::Array(
                v["labels"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|l| l["value"] != "JIRA-STAJ-42")
                    .cloned()
                    .collect(),
            );
            if v["name"] == "Yavaş açılan karşılama mesajı" {
                // rerun'da da kalsın → iki deneme, ürün hatası
                v["status"] = "failed".into();
                v["statusDetails"]["message"] = "expected: <A> but was: <B>".into();
            }
            data = v.to_string().into_bytes();
        }
        std::fs::write(tmp.path().join(&n), data).unwrap();
    }
    upload_zip(&app, zip_dir(tmp.path())).await;
    settle().await;
    assert_eq!(log.lock().unwrap().created.len(), 1, "koşum başına üst sınır aşılmaz");
    // ikinci koşum: aynı hata → yeni bug açılmaz, öncekine bağlanır
    upload_zip(&app, zip_dir(tmp.path())).await;
    settle().await;
    let created = log.lock().unwrap().created.len();
    assert!(created <= 2);
    let links: i64 = app
        .state
        .db
        .read(|c| Ok(c.query_row("SELECT COUNT(*) FROM bug_links WHERE source = 'eslesme'", [], |r| r.get(0))?))
        .await
        .unwrap();
    assert!(links >= 1, "aynı hata için tek bug");
}

#[tokio::test]
async fn test_sw_4_5_triage_rule_opencode_admin_precedence_and_history() {
    let app = app();
    let id = upload_sample(&app, Q).await;
    let run = run_json(&app, id).await;
    let failed = scenario_id(&run, "Yanlış şifrede özel mesaj");
    let broken = scenario_id(&run, "Şifremi unuttum bağlantısı");
    let (_, html) = app.get(&format!("/runs/{id}")).await;
    assert!(html.contains("Ürün hatası") && html.contains("Test kodu hatası") && html.contains("Kural"));
    // OpenCode düşük güven: öneri kalır, kural geçerli
    let key = run["senaryolar"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["senaryo"]["id"] == broken)
        .unwrap()["senaryo"]["scenario_key"]
        .as_str()
        .unwrap()
        .to_string();
    app.ci_json(
        &format!("/api/ci/runs/{id}/fix-result"),
        json!({ "scenario_key": key, "outcome": "no_change", "triage": { "category": "ortam", "reason": "ekran yok", "confidence": 0.4 } }),
    )
    .await;
    let (_, sp) = app.get(&format!("/scenarios/{broken}")).await;
    assert!(sp.contains("kaynak: Kural"));
    // OpenCode yüksek güven: geçerli olur
    app.ci_json(&format!("/api/ci/runs/{id}/fix-result"), json!({ "scenario_key": key, "outcome": "no_change", "triage": { "category": "ortam", "reason": "X11 bağlantısı yok", "confidence": 0.9 } })).await;
    let (_, sp) = app.get(&format!("/scenarios/{broken}")).await;
    assert!(sp.contains("Ortam sorunu") && sp.contains("kaynak: LLM"));
    // admin değiştirir: geçerli olur, eskiler geçmişte kalır
    let cookie = app.admin_cookie();
    let r = post_form(
        &app,
        &format!("/admin/scenarios/{failed}/triage"),
        &cookie,
        "category=test_kodu&reason=Beklenen+metin+eski",
    )
    .await;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    let (_, sp) = app.get(&format!("/scenarios/{failed}")).await;
    assert!(sp.contains("kaynak: Admin") && sp.contains("Karar geçmişi") && sp.contains("Ürün hatası"));
    // giriş yoksa değiştirilemez
    let r = post_form(&app, &format!("/admin/scenarios/{failed}/triage"), "", "category=urun&reason=x").await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    assert!(log_lines("triage kararı").iter().any(|l| l["kaynak"] == "admin"));
}

#[tokio::test]
async fn test_sw_4_5_agent_triage_changes_fix_target_without_fix_attempt() {
    let app = app();
    let id = upload_sample(&app, Q).await;
    let run = run_json(&app, id).await;
    let broken = scenario_id(&run, "Şifremi unuttum bağlantısı");
    let key = run["senaryolar"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["senaryo"]["id"] == broken)
        .unwrap()["senaryo"]["scenario_key"]
        .as_str()
        .unwrap()
        .to_string();
    let target = || async {
        let r = app
            .send(
                axum::http::Request::get(format!("/api/ci/runs/{id}/fix-candidates"))
                    .header("authorization", format!("Bearer {CI_TOKEN}"))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await;
        let list: Value = serde_json::from_str(&body_string(r).await).unwrap();
        let c = list.as_array().unwrap().iter().find(|c| c["scenario_key"] == key.as_str()).cloned();
        c.unwrap()["target"].as_str().unwrap().to_string()
    };
    assert_eq!(target().await, "opencode", "kural: broken → test kodu");
    let uri = format!("/api/ci/runs/{id}/triage");
    // düşük güven: öneri olarak kalır
    let body = json!({ "scenario_key": key, "triage": { "category": "urun", "reason": "emin değilim", "confidence": 0.4 } });
    assert_eq!(app.ci_json(&uri, body).await.0, StatusCode::OK);
    assert_eq!(target().await, "opencode");
    // yüksek güven: geçerli olur, ürün hatası düzeltmeye gitmez
    let body = json!({ "scenario_key": key, "triage": { "category": "urun", "reason": "Ekrandaki metin yanlış", "confidence": 0.9 } });
    assert_eq!(app.ci_json(&uri, body).await.0, StatusCode::OK);
    assert_eq!(target().await, "jira");
    let (_, sp) = app.get(&format!("/scenarios/{broken}")).await;
    assert!(sp.contains("Ürün hatası") && sp.contains("kaynak: LLM %90") && sp.contains("Ekrandaki metin yanlış"));
    let (_, html) = app.get(&format!("/runs/{id}")).await;
    assert!(!html.contains("class=\"duzeltme"), "değerlendirme düzeltme denemesi sayılmaz");
    let body = json!({ "scenario_key": key, "triage": { "category": "sacma", "reason": "x", "confidence": 0.9 } });
    assert_eq!(app.ci_json(&uri, body).await.0, StatusCode::BAD_REQUEST);
    let body = json!({ "scenario_key": "yok", "triage": { "category": "urun", "reason": "x", "confidence": 0.9 } });
    assert_eq!(app.ci_json(&uri, body).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_sw_7_1_fix_candidates_targets() {
    let app = app();
    let id = upload_sample(&app, Q).await;
    let (st, v) = app.ci_json(&format!("/api/ci/runs/{id}/fix-candidates"), json!(null)).await;
    let _ = st;
    // GET ucu
    let r = app
        .send(
            axum::http::Request::get(format!("/api/ci/runs/{id}/fix-candidates"))
                .header("authorization", format!("Bearer {CI_TOKEN}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r.status(), StatusCode::OK);
    let list: Value = serde_json::from_str(&body_string(r).await).unwrap();
    let _ = v;
    let t = |n: &str| {
        list.as_array().unwrap().iter().find(|c| c["name"] == n).unwrap()["target"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(t("Şifremi unuttum bağlantısı"), "opencode");
    assert_eq!(t("Yanlış şifrede özel mesaj"), "atla", "@sample-fail atlanır");
    let c = list
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "Şifremi unuttum bağlantısı")
        .unwrap();
    assert!(c["screenshot_url"].as_str().unwrap().starts_with("http://divan.test/files/"));
    assert_eq!(c["feature_file"], "features/giris.feature");
    // sahne ağacı fix isteğine metin olarak gider
    assert!(c["texts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["name"] == "Sahne ağacı (TestFX)" && t["content"].as_str().unwrap().contains("#girisButonu")));
}

#[tokio::test]
async fn test_sw_7_3_and_4_4_fix_result_box_and_badge_in_report() {
    let app = app();
    let id = upload_sample(&app, Q).await;
    let run = run_json(&app, id).await;
    let key = run["senaryolar"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["senaryo"]["name"] == "Şifremi unuttum bağlantısı")
        .unwrap()["senaryo"]["scenario_key"]
        .as_str()
        .unwrap()
        .to_string();
    let (st, _) = app
        .ci_json(
            &format!("/api/ci/runs/{id}/fix-result"),
            json!({ "scenario_key": key, "outcome": "mr_opened", "mr_iid": 17, "mr_url": "https://gitlab.sirket/ekip/javafx/-/merge_requests/17",
                    "branch": "auto-fix/run-1", "validation_passed": true, "summary": "Seçici #sifremiUnuttum yerine #girisButonu", "warnings": ["Assertion değişti"] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (_, html) = app.get(&format!("/runs/{id}")).await;
    assert!(html.contains("OpenCode düzeltmeleri"));
    assert!(html.contains("OpenCode !17"));
    assert!(html.contains("merge_requests/17"));
    assert!(html.contains("Assertion değişti"));
    assert!(log_lines("OpenCode denemesi bitti").iter().any(|l| l["mr"] == 17));
}

#[tokio::test]
async fn test_sw_7_5_healing_panel_counts_with_mr_webhook() {
    let app = app();
    let id = upload_sample(&app, Q).await;
    let run = run_json(&app, id).await;
    let key = run["senaryolar"].as_array().unwrap()[0]["senaryo"]["scenario_key"]
        .as_str()
        .unwrap()
        .to_string();
    for (iid, outcome) in [(1, "mr_opened"), (2, "draft_mr"), (3, "mr_opened")] {
        app.ci_json(
            &format!("/api/ci/runs/{id}/fix-result"),
            json!({ "scenario_key": key, "outcome": outcome, "mr_iid": iid }),
        )
        .await;
    }
    app.ci_json(
        &format!("/api/ci/runs/{id}/fix-result"),
        json!({ "scenario_key": key, "outcome": "no_change" }),
    )
    .await;
    let mr = |iid: i64, state: &str| json!({ "object_kind": "merge_request", "object_attributes": { "iid": iid, "state": state }, "project": { "id": 55, "path_with_namespace": "ekip/javafx" } });
    hook(&app, "test-webhook-token", mr(1, "merged")).await;
    hook(&app, "test-webhook-token", mr(2, "closed")).await;
    let days = app
        .state
        .db
        .read(|c| divan::web::pages::healing_days(c, chrono::Utc::now().date_naive()))
        .await
        .unwrap();
    assert_eq!(days.len(), 30, "son 30 gece");
    let today = days.last().unwrap();
    assert_eq!((today.attempts, today.mrs, today.merged, today.rejected), (4, 3, 1, 1));
    let (st, html) = app.get("/healing").await;
    assert_eq!(st, StatusCode::OK);
    assert!(html.contains("Birleştirilen"));
}

#[tokio::test]
async fn test_sw_7_7_previous_successful_fix_given_as_example() {
    let app = app();
    let id = upload_sample(&app, Q).await;
    let run = run_json(&app, id).await;
    let key = run["senaryolar"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["senaryo"]["name"] == "Şifremi unuttum bağlantısı")
        .unwrap()["senaryo"]["scenario_key"]
        .as_str()
        .unwrap()
        .to_string();
    app.ci_json(&format!("/api/ci/runs/{id}/fix-result"), json!({ "scenario_key": key, "outcome": "mr_opened", "mr_iid": 5, "diff": "-robot.clickOn(\"#sifremiUnuttum\")\n+robot.clickOn(\"#sifreSifirla\")" })).await;
    hook(&app, "test-webhook-token", json!({ "object_kind": "merge_request", "object_attributes": { "iid": 5, "state": "merged" }, "project": { "id": 55, "path_with_namespace": "ekip/javafx" } })).await;
    // yeni koşumda benzer senaryo
    let id2 = upload_sample(&app, Q).await;
    let r = app
        .send(
            axum::http::Request::get(format!("/api/ci/runs/{id2}/fix-candidates"))
                .header("authorization", format!("Bearer {CI_TOKEN}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await;
    let list: Value = serde_json::from_str(&body_string(r).await).unwrap();
    let c = list.as_array().unwrap().iter().find(|c| c["target"] == "opencode").unwrap();
    assert_eq!(c["examples"].as_array().unwrap().len(), 1);
    assert!(c["examples"][0]["diff"].as_str().unwrap().contains("#sifreSifirla"));
}

#[tokio::test]
async fn test_sw_7_4_fix_button_triggers_only_fix_job_via_gitlab_api() {
    let got: Arc<Mutex<Vec<(String, String, Value)>>> = Default::default();
    async fn trigger(
        State(g): State<Arc<Mutex<Vec<(String, String, Value)>>>>,
        Path(p): Path<String>,
        headers: HeaderMap,
        Json(v): Json<Value>,
    ) -> Json<Value> {
        g.lock()
            .unwrap()
            .push((p, headers["private-token"].to_str().unwrap().to_string(), v));
        Json(json!({ "id": 4242, "web_url": "https://gitlab/p/-/pipelines/4242" }))
    }
    let url = spawn_fake(
        Router::new()
            .route("/api/v4/projects/{p}/pipeline", post(trigger))
            .with_state(got.clone()),
    )
    .await;
    let app = app_with(move |c| {
        c.gitlab_url = Some(url);
        c.gitlab_token = Some(divan::config::Secret::new("glpat-gizli-token"));
    });
    let id = upload_sample(&app, Q).await;
    // giriş yoksa düğme çalışmaz
    let r = post_form(&app, &format!("/admin/runs/{id}/fix"), "", "").await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = post_form(&app, &format!("/admin/runs/{id}/fix"), &app.admin_cookie(), "").await;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    let (proj, tok, body) = got.lock().unwrap()[0].clone();
    assert_eq!(proj, "55");
    assert_eq!(tok, "glpat-gizli-token");
    assert_eq!(body["ref"], "main");
    let vars = body["variables"].as_array().unwrap();
    assert!(vars.iter().any(|v| v["key"] == "ULAK_FIX_ONLY" && v["value"] == "true"));
    assert!(vars
        .iter()
        .any(|v| v["key"] == "ULAK_RUN_ID" && v["value"] == id.to_string().as_str()));
    assert!(
        !vars.iter().any(|v| v["key"] == "ULAK_FIX_SCENARIO_ID"),
        "koşum düğmesi: tüm adaylar"
    );
    // senaryo düğmesi: yalnızca o senaryo
    let sid = scenario_id(&run_json(&app, id).await, "Yanlış şifrede özel mesaj");
    let (_, page) = app.get_admin(&format!("/scenarios/{sid}")).await;
    assert!(page.contains(&format!("/admin/scenarios/{sid}/fix")));
    let r = post_form(&app, &format!("/admin/scenarios/{sid}/fix"), &app.admin_cookie(), "").await;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    assert_eq!(r.headers()["location"], format!("/scenarios/{sid}?notice=fix").as_str());
    let g = got.lock().unwrap();
    let vars = g[1].2["variables"].as_array().unwrap();
    assert!(vars
        .iter()
        .any(|v| v["key"] == "ULAK_FIX_SCENARIO_ID" && v["value"] == sid.to_string().as_str()));
}

#[tokio::test]
async fn test_sw_9_2_gitlab_token_not_in_error_messages_or_logs() {
    // GitLab hata döner ve yanıtında token'ı yansıtır
    async fn bad(headers: HeaderMap) -> (StatusCode, String) {
        (
            StatusCode::UNAUTHORIZED,
            format!("401 Unauthorized token={}", headers["private-token"].to_str().unwrap()),
        )
    }
    let url = spawn_fake(Router::new().route("/api/v4/projects/{p}/pipeline", post(bad))).await;
    let app = app_with(move |c| {
        c.gitlab_url = Some(url);
        c.gitlab_token = Some(divan::config::Secret::new("glpat-COK-GIZLI-9"));
    });
    let id = upload_sample(&app, Q).await;
    let r = post_form(&app, &format!("/admin/runs/{id}/fix"), &app.admin_cookie(), "").await;
    assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
    let body = body_string(r).await;
    assert!(body.contains("401"));
    assert!(!body.contains("glpat-COK-GIZLI-9"), "hata mesajında token görünmez");
    let all = divan::logging::test_capture().lock().unwrap().join("\n");
    assert!(!all.contains("glpat-COK-GIZLI-9"), "logda token görünmez");
    assert!(!all.contains("jira-gizli-pat"));
    assert!(!all.contains("test-ci-token"));
}

// --- Jira şablonu, zorunlu alanlar ve bug formu; DOORS ayarları -----------------------------

#[tokio::test]
async fn test_sw_6_1_gecersiz_token_proje_hatasi_yerine_soylenir() {
    let log: JL = Default::default();
    log.lock().unwrap().token_invalid = true;
    let url = fake_jira(log.clone()).await;
    let app = app_with(jira_cfg(url, divan::config::JiraMode::Off));
    let cookie = app.admin_cookie();
    let id = upload_sample(&app, Q).await;
    let sid = scenario_id(&run_json(&app, id).await, "Yanlış şifrede özel mesaj");
    let r = post_form(&app, &format!("/admin/scenarios/{sid}/jira"), &cookie, "").await;
    let body = body_string(r).await;
    assert!(body.contains("JIRA_TOKEN geçersiz"), "{body}");
    assert!(!body.contains("Ek alanlar") && !body.contains("jira-gizli-pat"), "{body}");
    // token geçerliyse aynı hata proje anahtarına ve izne yönlendirir
    let e = divan::jira::jira_error(400, &json!({ "errors": { "project": "yok" } }));
    assert!(e.contains("JIRA_PROJECT") && !e.contains("Ek alanlar"), "{e}");
}

#[tokio::test]
async fn test_sw_6_1_required_fields_listed_and_bug_form_sends_them() {
    let log: JL = Default::default();
    log.lock().unwrap().require_field = Some("customfield_10200".into());
    let url = fake_jira(log.clone()).await;
    let app = app_with(jira_cfg(url, divan::config::JiraMode::Off));
    let cookie = app.admin_cookie();
    let id = upload_sample(&app, Q).await;
    let sid = scenario_id(&run_json(&app, id).await, "Yanlış şifrede özel mesaj");

    // zorunlu alan şablonda yokken: Jira'nın hatası alan adıyla ve ne yapılacağıyla gösterilir
    let r = post_form(&app, &format!("/admin/scenarios/{sid}/jira"), &cookie, "").await;
    let body = body_string(r).await;
    assert!(body.contains("customfield_10200: Faz is required."), "{body}");
    assert!(body.contains("Ek alanlar"));
    // formdan gönderilip Jira reddederse: form, girilen değerlerle ve hatayla yeniden gelir
    let r = post_form(
        &app,
        &format!("/admin/scenarios/{sid}/jira"),
        &cookie,
        "ozet=Benim+ozetim&aciklama=x&ek=",
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
    let body = body_string(r).await;
    assert!(
        body.contains(r#"value="Benim ozetim""#) && body.contains("Faz is required."),
        "{body}"
    );

    // Ayarlar: Jira alanları zorunlu/izinli değerleriyle listelenir
    let (st, page) = app.get_admin("/admin/ayarlar?alanlar=1").await;
    assert_eq!(st, StatusCode::OK);
    assert!(page.contains("customfield_10200") && page.contains("zorunlu") && page.contains("10300"));
    assert!(page.contains("Yazılım"));

    // şablon: özet biçimi + ek alanlar (öncelik, yer tutuculu metin)
    let form = format!(
        "ozet={}&aciklama={}&alanlar={}",
        urlencoding::encode("[E2E] {{senaryo}} ({{branch}})"),
        urlencoding::encode("Rapor: {{rapor}}\n{noformat}{{hata}}{noformat}"),
        urlencoding::encode(r#"{"priority": {"name": "Major"}, "components": [{"name": "UI"}]}"#)
    );
    let r = post_form(&app, "/admin/ayarlar/jira", &cookie, &form).await;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    // bozuk JSON kaydedilmez, girilen metin kaybolmaz
    let r = post_form(&app, "/admin/ayarlar/jira", &cookie, "ozet=x&aciklama=y&alanlar=%7Bbozuk").await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert!(body_string(r).await.contains("{bozuk"));

    // form: şablondan dolu; zorunlu "Faz" seçim listesi olarak, öncelik varsayılanlı ama şablonda olduğu için gösterilir
    let (st, f) = app.get_admin(&format!("/admin/scenarios/{sid}/jira")).await;
    assert_eq!(st, StatusCode::OK);
    assert!(f.contains("[E2E] Yanlış şifrede özel mesaj (main)"), "{f}");
    assert!(f.contains(r#"name="alan.customfield_10200""#) && f.contains(r#"<option value="10301""#));
    assert!(f.contains(r#"name="alan.components""#), "şablondaki çoklu alan formda");
    assert!(f.contains(&format!("/scenarios/{sid}")), "rapor linki açıklamada");

    let send = format!(
        "ozet={}&aciklama=a&ek=&alan.customfield_10200=10301&tur.customfield_10200={}&alan.components=500&alan.components=501&tur.components={}&alan.priority=Critical&tur.priority={}",
        urlencoding::encode("Elle özet"),
        urlencoding::encode("option||1"),
        urlencoding::encode("array|component|1"),
        urlencoding::encode("priority||0"),
    );
    let r = post_form(&app, &format!("/admin/scenarios/{sid}/jira"), &cookie, &send).await;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    let g = log.lock().unwrap();
    let f = &g.created[0]["fields"];
    assert_eq!(f["summary"], "Elle özet");
    assert_eq!(f["customfield_10200"], json!({ "id": "10301" }));
    assert_eq!(f["components"], json!([{ "id": "500" }, { "id": "501" }]));
    assert_eq!(f["priority"], json!({ "name": "Critical" }), "formdaki değer şablonu ezer");
    assert_eq!(f["labels"], json!(["divan"]), "gereksinim numarası label olmaz");
    assert_eq!(f["project"]["key"], "STAJ");
}

#[tokio::test]
async fn test_sw_6_3_auto_bug_uses_template_fields() {
    let log: JL = Default::default();
    log.lock().unwrap().require_field = Some("customfield_10200".into());
    let url = fake_jira(log.clone()).await;
    let app = app_with(jira_cfg(url, divan::config::JiraMode::On));
    let form = format!(
        "ozet={}&aciklama=x&alanlar={}",
        urlencoding::encode("{{proje}}: {{senaryo}}"),
        urlencoding::encode(r#"{"customfield_10200": {"value": "Yazılım"}, "labels": ["otomasyon"]}"#)
    );
    let r = post_form(&app, "/admin/ayarlar/jira", &app.admin_cookie(), &form).await;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    app.ci_post(&format!("/api/ci/runs?{Q}"), "application/zip", zip_without_jira_tag())
        .await;
    let mut created = vec![];
    for _ in 0..50 {
        settle().await;
        created = log.lock().unwrap().created.clone();
        if !created.is_empty() {
            break;
        }
    }
    assert!(!created.is_empty(), "otomatik bug açılmadı");
    let f = &created[0]["fields"];
    assert_eq!(f["customfield_10200"]["value"], "Yazılım");
    assert!(f["summary"].as_str().unwrap().starts_with("ekip/javafx: "), "{f}");
    let labels = f["labels"].as_array().unwrap();
    assert_eq!(
        labels,
        &vec![json!("divan"), json!("otomasyon")],
        "eşleşme label'ı + şablondaki label; gereksinim numarası değil"
    );
}

#[tokio::test]
async fn test_sw_6_4_doors_settings_used_in_dxl_csv_and_links() {
    let app = app_with(|c| c.doors_dxl = true);
    let cookie = app.admin_cookie();
    let id = upload_sample(&app, Q).await;
    let form = "modul=%2FProje%2FSRS&id_oznitelik=Object+Identifier&sonuc_oznitelik=Test+Result&tarih_oznitelik=&jira_oznitelik=Jira&rapor_oznitelik=&gecti=Passed&kaldi=Failed&atlandi=Skipped&kosulmadi=Not+Run&link_sablonu=doors%3A%2F%2Fdoors.sirket.local%3A36677%2F%3Furn%3Dx-%7B%7Bno%7D%7D";
    let r = post_form(&app, "/admin/ayarlar/doors", &cookie, form).await;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    let (_, dxl) = app.get(&format!("/runs/{id}/doors.dxl")).await;
    assert!(dxl.contains("string modulYolu = \"/Proje/SRS\""));
    assert!(dxl.contains("m = edit(modulYolu, false)"));
    assert!(dxl.contains("string idAttr = \"Object Identifier\""));
    assert!(dxl.contains("string dateAttr = \"\""), "boş öznitelik yazılmaz");
    assert!(dxl.contains("\"Failed\"") && !dxl.contains("\"Kaldı\""));
    let (_, csv) = app.get(&format!("/runs/{id}/doors.csv")).await;
    assert!(csv.contains("DOORS-1001,Geçerli bilgilerle giriş,Giriş ekranı,Passed"));
    let sid = scenario_id(&run_json(&app, id).await, "Yanlış şifrede özel mesaj");
    let (_, page) = app.get(&format!("/scenarios/{sid}")).await;
    assert!(
        page.contains(r#"href="doors://doors.sirket.local:36677/?urn=x-1003""#),
        "DOORS rozeti link"
    );
    // ayarlar yeniden açılışta veritabanından okunur
    let c = app.state.db.read_blocking(divan::ayarlar::load).unwrap();
    assert_eq!(c.doors.modul, "/Proje/SRS");
    // boş kimlik özniteliği kaydedilmez
    let r = post_form(&app, "/admin/ayarlar/doors", &cookie, "id_oznitelik=").await;
    assert!(r.status().is_client_error() || r.status().is_server_error());
}

#[tokio::test]
async fn test_sw_6_4_doors_csv_settings_kept_when_dxl_off() {
    let app = app();
    let cookie = app.admin_cookie();
    let (_, page) = app.get_admin("/admin/ayarlar").await;
    assert!(page.contains("DOORS_DXL=true") && page.contains(r#"type="hidden" name="id_oznitelik""#));
    // DXL alanları gizliyken kaydetmek onları silmez; CSV sonuç değerleri değişir
    let form = "modul=&id_oznitelik=Absolute+Number&sonuc_oznitelik=Test+Sonucu&tarih_oznitelik=Test+Tarihi&jira_oznitelik=Jira&rapor_oznitelik=Test+Raporu&gecti=Passed&kaldi=Failed&atlandi=Skipped&kosulmadi=Not+Run&link_sablonu=";
    let r = post_form(&app, "/admin/ayarlar/doors", &cookie, form).await;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    let id = upload_sample(&app, Q).await;
    let (_, csv) = app.get(&format!("/runs/{id}/doors.csv")).await;
    assert!(csv.contains("DOORS-1003,Yanlış şifrede özel mesaj,Giriş ekranı,Failed"), "{csv}");
    assert_eq!(app.state.ayarlar.get().doors.id_oznitelik, "Absolute Number");
}

// --- Jira bug taslakları: gözlem modunda hazırlanır, admin tek tıkla açar ------------------------

async fn drafts(app: &TestApp) -> Vec<(i64, String, String, Option<String>)> {
    app.state
        .db
        .read(|c| {
            let mut st = c.prepare("SELECT id, status, summary, jira_key FROM bug_taslaklari ORDER BY id")?;
            let r = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
            Ok(r.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .unwrap()
}

async fn wait_drafts(app: &TestApp, n: usize) -> Vec<(i64, String, String, Option<String>)> {
    for _ in 0..50 {
        let d = drafts(app).await;
        if d.len() >= n {
            return d;
        }
        settle().await;
    }
    drafts(app).await
}

#[tokio::test]
async fn test_sw_6_3_draft_prepared_then_opened_with_one_click() {
    let log: JL = Default::default();
    let url = fake_jira(log.clone()).await;
    let app = app_with(jira_cfg(url, divan::config::JiraMode::Observe));
    let cookie = app.admin_cookie();
    let form = format!(
        "ozet={}&aciklama=x&alanlar={}",
        urlencoding::encode("[E2E] {{senaryo}}"),
        urlencoding::encode(r#"{"priority": {"name": "Major"}}"#)
    );
    post_form(&app, "/admin/ayarlar/jira", &cookie, &form).await;
    let id = upload_zip(&app, zip_without_jira_tag()).await;
    let d = wait_drafts(&app, 1).await;
    assert_eq!(d.len(), 1, "ürün hatası için tek taslak");
    assert_eq!(d[0].1, "bekliyor");
    assert_eq!(d[0].2, "[E2E] Yanlış şifrede özel mesaj");
    assert!(log.lock().unwrap().created.is_empty(), "taslak Jira'ya yazılmaz");

    // koşum, senaryo ve admin sayfalarında görünür; giriş yoksa düğme yok
    let (_, run) = app.get(&format!("/runs/{id}")).await;
    assert!(run.contains("Jira bug taslakları") && run.contains("[E2E] Yanlış şifrede özel mesaj"));
    assert!(!run.contains("/admin/taslaklar/"), "giriş yapmamış kullanıcıya düğme yok");
    let (_, admin) = app.get_admin("/admin").await;
    assert!(admin.contains("Onay bekleyen Jira bug taslakları (1)") && admin.contains(&format!("/admin/taslaklar/{}/ac", d[0].0)));

    // ertesi koşumda aynı hata: yeni taslak birikmez
    upload_zip(&app, zip_without_jira_tag()).await;
    settle().await;
    settle().await;
    assert_eq!(drafts(&app).await.len(), 1);

    // tek tıkla aç: taslağın içeriğiyle bug, ekran görüntüsü, senaryo bağlanır
    let r = post_form(&app, &format!("/admin/taslaklar/{}/ac", d[0].0), &cookie, "geri=%2Fadmin").await;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    assert_eq!(r.headers()["location"], "/admin");
    {
        let g = log.lock().unwrap();
        assert_eq!(g.created.len(), 1);
        let f = &g.created[0]["fields"];
        assert_eq!(f["summary"], "[E2E] Yanlış şifrede özel mesaj");
        assert_eq!(f["priority"]["name"], "Major");
        assert_eq!(g.attachments, vec!["BUG-1", "BUG-1"], "ekran görüntüsü + video");
    }
    let d = drafts(&app).await;
    assert_eq!((d[0].1.as_str(), d[0].3.as_deref()), ("acildi", Some("BUG-1")));
    // ikinci tık bir şey açmaz
    let r = post_form(&app, &format!("/admin/taslaklar/{}/ac", d[0].0), &cookie, "").await;
    assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(log.lock().unwrap().created.len(), 1);
    let sid = scenario_id(&run_json(&app, id).await, "Yanlış şifrede özel mesaj");
    let (_, page) = app.get(&format!("/scenarios/{sid}")).await;
    assert!(page.contains("BUG-1"));
}

#[tokio::test]
async fn test_sw_6_3_draft_edit_and_dismiss_and_opencode_urun_creates_draft() {
    let log: JL = Default::default();
    let url = fake_jira(log.clone()).await;
    let app = app_with(jira_cfg(url, divan::config::JiraMode::Observe));
    let cookie = app.admin_cookie();
    let id = upload_zip(&app, zip_without_jira_tag()).await;
    let d = wait_drafts(&app, 1).await;
    let sid = scenario_id(&run_json(&app, id).await, "Yanlış şifrede özel mesaj");

    // düzenleyip aç: form taslaktan dolu, gönderince taslak "açıldı"
    let (st, f) = app.get_admin(&format!("/admin/scenarios/{sid}/jira?taslak={}", d[0].0)).await;
    assert_eq!(st, StatusCode::OK);
    assert!(f.contains(&format!(r#"name="taslak" value="{}""#, d[0].0)));
    assert!(
        f.contains("[Otomasyon] Yanlış şifrede özel mesaj: expected: &#60;Şifre hatalı&#62;")
            || f.contains("expected: &lt;Şifre hatalı&gt;"),
        "taslağın özeti formda"
    );
    let r = post_form(
        &app,
        &format!("/admin/scenarios/{sid}/jira"),
        &cookie,
        &format!("ozet=Elle+duzenlendi&aciklama=a&ek=&taslak={}", d[0].0),
    )
    .await;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    assert_eq!(log.lock().unwrap().created[0]["fields"]["summary"], "Elle duzenlendi");
    assert_eq!(drafts(&app).await[0].1, "acildi");

    // OpenCode "ürün hatası" dedi (broken senaryo, kural taslak açmazdı): taslak hazırlanır
    let run = run_json(&app, id).await;
    let key = run["senaryolar"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["senaryo"]["name"] == "Şifremi unuttum bağlantısı")
        .unwrap()["senaryo"]["scenario_key"]
        .as_str()
        .unwrap()
        .to_string();
    app.ci_json(
        &format!("/api/ci/runs/{id}/fix-result"),
        json!({ "scenario_key": key, "outcome": "no_change", "summary": "Uygulamada bağlantı yok",
                "triage": { "category": "urun", "reason": "Şifremi unuttum bağlantısı ekranda hiç yok", "confidence": 0.9 } }),
    )
    .await;
    let d = drafts(&app).await;
    assert_eq!(d.len(), 2, "{d:?}");
    assert_eq!(d[1].1, "bekliyor");
    let (_, html) = app.get_admin(&format!("/runs/{id}")).await;
    assert!(html.contains("OpenCode: ürün hatası") && html.contains("Şifremi unuttum bağlantısı ekranda hiç yok"));
    // düşük güvenli öneri taslak açmaz
    app.ci_json(
        &format!("/api/ci/runs/{id}/fix-result"),
        json!({ "scenario_key": key, "outcome": "no_change", "triage": { "category": "urun", "reason": "emin değil", "confidence": 0.3 } }),
    )
    .await;
    assert_eq!(drafts(&app).await.len(), 2);

    // yok say
    let r = post_form(&app, &format!("/admin/taslaklar/{}/yoksay", d[1].0), &cookie, "").await;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    assert_eq!(drafts(&app).await[1].1, "yok_sayildi");
    assert_eq!(log.lock().unwrap().created.len(), 1, "yok sayılan açılmaz");
}

async fn cands(app: &TestApp, id: i64) -> Value {
    let r = app
        .send(
            axum::http::Request::get(format!("/api/ci/runs/{id}/fix-candidates"))
                .header("authorization", format!("Bearer {CI_TOKEN}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await;
    serde_json::from_str::<Value>(&body_string(r).await).unwrap()
}

#[tokio::test]
async fn test_sw_7_2_open_fix_mr_blocks_new_candidate_until_closed() {
    let app = app();
    let id = upload_sample(&app, Q).await;
    let list = cands(&app, id).await;
    let c = list
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "Şifremi unuttum bağlantısı")
        .unwrap()
        .clone();
    assert_eq!(c["target"], "opencode");
    app.ci_json(
        &format!("/api/ci/runs/{id}/fix-result"),
        json!({ "scenario_key": c["scenario_key"], "outcome": "draft_mr", "mr_iid": 9, "branch": "auto-fix/x" }),
    )
    .await;
    let id2 = upload_sample(&app, Q).await;
    let list = cands(&app, id2).await;
    let c2 = list
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "Şifremi unuttum bağlantısı")
        .unwrap()
        .clone();
    assert_eq!(c2["target"], "acik-mr", "açık MR varken yeni deneme yok");
    hook(
        &app,
        "test-webhook-token",
        json!({ "object_kind": "merge_request", "object_attributes": { "iid": 9, "state": "closed" }, "project": { "id": 55, "path_with_namespace": "ekip/javafx" } }),
    )
    .await;
    let list = cands(&app, id2).await;
    let c3 = list
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "Şifremi unuttum bağlantısı")
        .unwrap()
        .clone();
    assert_eq!(c3["target"], "opencode", "MR kapanınca yeniden aday");
}

#[tokio::test]
async fn test_sw_6_3_draft_prepared_even_if_jira_unreachable() {
    // Jira kapalı (bağlantı reddedilir): gözlem modunda taslak yine hazırlanır
    let app = app_with(jira_cfg("http://127.0.0.1:9".into(), divan::config::JiraMode::Observe));
    upload_zip(&app, zip_without_jira_tag()).await;
    let d = wait_drafts(&app, 1).await;
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].1, "bekliyor");
}

#[tokio::test]
async fn test_sw_3_5_yarida_kalan_test_pipeline_bitince_kapanir_ve_fix_baslar() {
    let got: Arc<Mutex<Vec<(String, String, Value)>>> = Default::default();
    async fn trigger(
        State(g): State<Arc<Mutex<Vec<(String, String, Value)>>>>,
        Path(p): Path<String>,
        headers: HeaderMap,
        Json(v): Json<Value>,
    ) -> Json<Value> {
        g.lock()
            .unwrap()
            .push((p, headers["private-token"].to_str().unwrap().to_string(), v));
        Json(json!({ "id": 4343 }))
    }
    let url = spawn_fake(
        Router::new()
            .route("/api/v4/projects/{p}/pipeline", post(trigger))
            .with_state(got.clone()),
    )
    .await;
    let app = app_with(move |c| {
        c.gitlab_url = Some(url);
        c.gitlab_token = Some(divan::config::Secret::new("glpat-gizli-token"));
    });
    // test işi koşumu açtı, sonuçların bir kısmı geldi, sonra yarıda kaldı (iptal / page file)
    let (st, v) = app
        .ci_json(
            "/api/ci/runs/start",
            json!({ "project_id": "55", "project_path": "ekip/javafx", "branch": "main", "pipeline_id": "9001", "expected": [] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let id = v["run_id"].as_i64().unwrap();
    let (st, b) = app
        .ci_post(&format!("/api/ci/runs/{id}/upload"), "application/zip", zip_dir(&sample_dir()))
        .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(run_json(&app, id).await["kosum"]["status"], "running");
    // pipeline iptal edildi: report ve fix işleri hiç koşmadı
    let mut h = pipeline_hook("canceled", "schedule");
    // gece schedule'ının kendi değişkenleri: fix açık; bunlar başlatılan fix pipeline'ına aktarılır
    h["object_attributes"]["variables"] = json!([
        { "key": "ULAK_FIX", "value": "on" },
        { "key": "ULAK_FIX_MAX", "value": "5" },
        { "key": "UYGULAMA_SURUMU", "value": "2.1.0" },
        { "key": "BASKA", "value": "x" }
    ]);
    h["builds"] = json!([
        { "name": "test", "stage": "test", "status": "canceled" },
        { "name": "report", "stage": "report", "status": "canceled" },
        { "name": "fix", "stage": "fix", "status": "canceled" }
    ]);
    assert_eq!(hook(&app, "test-webhook-token", h.clone()).await, StatusCode::OK);
    settle().await;
    let run = run_json(&app, id).await;
    assert_eq!(run["kosum"]["status"], "interrupted", "koşum 'çalışıyor'da kalmaz");
    assert!(run["kosum"]["total"].as_i64().unwrap() > 0, "gelen sonuçlar duruyor");
    let g = got.lock().unwrap().clone();
    assert_eq!(g.len(), 1, "fix pipeline'ı kendiliğinden başlatıldı");
    let vars = g[0].2["variables"].as_array().unwrap();
    assert!(vars.iter().any(|v| v["key"] == "ULAK_FIX_ONLY" && v["value"] == "true"));
    assert!(vars
        .iter()
        .any(|v| v["key"] == "ULAK_RUN_ID" && v["value"] == id.to_string().as_str()));
    for (k, val) in [("ULAK_FIX", "on"), ("ULAK_FIX_MAX", "5"), ("UYGULAMA_SURUMU", "2.1.0")] {
        assert!(vars.iter().any(|v| v["key"] == k && v["value"] == val), "{k} aktarıldı");
    }
    assert!(!vars.iter().any(|v| v["key"] == "BASKA"), "ilgisiz değişken aktarılmaz");
    assert!(!log_lines("fix pipeline'ı kendiliğinden başlatıldı").is_empty());
    // aynı olay tekrar gelirse ikinci kez başlatılmaz
    hook(&app, "test-webhook-token", h).await;
    settle().await;
    assert_eq!(got.lock().unwrap().len(), 1);
    // fix işi koştuysa (normal bitiş) başlatılmaz
    let mut h2 = pipeline_hook("failed", "schedule");
    h2["object_attributes"]["id"] = json!(9002);
    h2["builds"] = json!([{ "name": "fix", "stage": "fix", "status": "success" }]);
    let (_, v2) = app
        .ci_json(
            "/api/ci/runs/start",
            json!({ "project_id": "55", "project_path": "ekip/javafx", "branch": "main", "pipeline_id": "9002", "expected": [] }),
        )
        .await;
    let id2 = v2["run_id"].as_i64().unwrap();
    app.ci_post(&format!("/api/ci/runs/{id2}/upload"), "application/zip", zip_dir(&sample_dir()))
        .await;
    hook(&app, "test-webhook-token", h2).await;
    settle().await;
    assert_eq!(run_json(&app, id2).await["kosum"]["status"], "interrupted");
    assert_eq!(got.lock().unwrap().len(), 1, "fix işi koşmuş pipeline için tekrar başlatılmaz");
    // gündüz schedule'ı ULAK_FIX=off: yarıda kalsa da fix başlatılmaz (koşum yine kapanır)
    let (_, v3) = app
        .ci_json(
            "/api/ci/runs/start",
            json!({ "project_id": "55", "project_path": "ekip/javafx", "branch": "main", "pipeline_id": "9003", "expected": [] }),
        )
        .await;
    let id3 = v3["run_id"].as_i64().unwrap();
    app.ci_post(&format!("/api/ci/runs/{id3}/upload"), "application/zip", zip_dir(&sample_dir()))
        .await;
    let mut h3 = pipeline_hook("canceled", "schedule");
    h3["object_attributes"]["id"] = json!(9003);
    h3["object_attributes"]["variables"] = json!([{ "key": "ULAK_FIX", "value": "off" }]);
    h3["builds"] = json!([{ "name": "test", "stage": "test", "status": "canceled" }]);
    hook(&app, "test-webhook-token", h3).await;
    settle().await;
    assert_eq!(run_json(&app, id3).await["kosum"]["status"], "interrupted");
    assert_eq!(got.lock().unwrap().len(), 1, "ULAK_FIX=off olan pipeline için fix başlatılmaz");
    assert!(!log_lines("ULAK_FIX=off: yarıda kalsa da fix başlatılmaz").is_empty());
}

#[tokio::test]
async fn test_sw_6_1_video_siniri_asilinca_eklenmez() {
    let log: JL = Default::default();
    let url = fake_jira(log.clone()).await;
    // JIRA_VIDEO_MAX_MB=0: video eklenmez, yalnızca ekran görüntüsü
    let app = app_with(move |c| {
        jira_cfg(url, divan::config::JiraMode::Observe)(c);
        c.jira_video_max_mb = 0;
    });
    let id = upload_zip(&app, zip_without_jira_tag()).await;
    settle().await;
    let sid = scenario_id(&run_json(&app, id).await, "Yanlış şifrede özel mesaj");
    post_form(&app, &format!("/admin/scenarios/{sid}/jira"), &app.admin_cookie(), "").await;
    let g = log.lock().unwrap();
    assert_eq!(g.created.len(), 1);
    assert_eq!(g.ek_adlari.len(), 1, "{:?}", g.ek_adlari);
    assert!(g.ek_adlari[0].starts_with("ekran-"));
}
