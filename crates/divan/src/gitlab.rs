//! GitLab: webhook alma (SW-3.6, SW-9.3, SW-7.5) ve API ile fix işini tetikleme (SW-7.4).
//! Token yalnızca yapılandırmadan okunur, hata mesajlarına ve loga yazılmaz (SW-9.2).

use crate::config::redact;
use crate::db::now;
use crate::AppState;
use anyhow::{bail, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::io::Read;

/// Pipeline Hook: pipelines tablosunu günceller. Gece (schedule) pipeline'ı bittiyse true.
pub fn apply_pipeline_event(c: &Connection, v: &Value) -> Result<Option<(i64, String, String, Option<String>)>> {
    let attrs = &v["object_attributes"];
    let project = &v["project"];
    let pid = attrs["id"]
        .as_i64()
        .map(|i| i.to_string())
        .or_else(|| attrs["id"].as_str().map(String::from));
    let Some(pipeline_id) = pid else { bail!("pipeline id yok") };
    let status = attrs["status"].as_str().unwrap_or("unknown").to_string();
    let ci = common::api::CiInfo {
        project_id: project["id"].as_i64().map(|i| i.to_string()),
        project_path: project["path_with_namespace"].as_str().unwrap_or("").to_string(),
        project_url: project["web_url"].as_str().map(String::from),
        ..Default::default()
    };
    let project_id = crate::defterdar::ensure_project(c, &ci)?;
    let url = attrs["url"]
        .as_str()
        .map(String::from)
        .or_else(|| ci.project_url.as_ref().map(|u| format!("{u}/-/pipelines/{pipeline_id}")));
    let source = attrs["source"].as_str().map(String::from);
    c.execute(
        "INSERT INTO pipelines (project_id, pipeline_id, ref, status, source, url, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(project_id, pipeline_id) DO UPDATE SET status = excluded.status, ref = COALESCE(excluded.ref, ref),
             source = COALESCE(excluded.source, source), url = COALESCE(excluded.url, url), updated_at = excluded.updated_at",
        params![project_id, pipeline_id, attrs["ref"].as_str(), status, source, url, now()],
    )?;
    tracing::info!(proje = %ci.project_path, pipeline_id = %pipeline_id, durum = %status, "webhook alındı");
    Ok(Some((project_id, pipeline_id, status, source)))
}

/// Merge Request Hook: auto-fix MR'ının durumu (SW-7.5: birleştirilen / reddedilen).
pub fn apply_mr_event(c: &Connection, v: &Value) -> Result<usize> {
    let attrs = &v["object_attributes"];
    let Some(iid) = attrs["iid"].as_i64() else { return Ok(0) };
    let state = match attrs["state"].as_str().unwrap_or("") {
        "merged" => "merged",
        "closed" => "closed",
        _ => "opened",
    };
    let project_gid = v["project"]["id"].as_i64().map(|i| i.to_string());
    let path = v["project"]["path_with_namespace"].as_str().unwrap_or("");
    let project_id: Option<i64> = c
        .query_row(
            "SELECT id FROM projects WHERE gitlab_id = ?1 OR path = ?2 LIMIT 1",
            params![project_gid, path],
            |r| r.get(0),
        )
        .optional()?;
    let Some(pid) = project_id else { return Ok(0) };
    let n = c.execute(
        "UPDATE fix_attempts SET mr_state = ?3, updated_at = ?4 WHERE project_id = ?1 AND mr_iid = ?2",
        params![pid, iid, state, now()],
    )?;
    if n > 0 {
        tracing::info!(proje = path, mr = iid, durum = state, "webhook alındı");
    }
    Ok(n)
}

/// GitLab ve Jira için HTTPS istemcisi: sistem sertifika deposu ya da `DIVAN_CA_DOSYASI` (sertifika dosyası ya da klasörü).
pub const CA_ENV: &str = "DIVAN_CA_DOSYASI";

pub fn agent() -> ureq::Agent {
    let (tls, err) = common::tls::config_or_platform(&[CA_ENV]);
    if let Some(e) = err {
        tracing::error!(hata = %e, "CA dosyası kullanılamadı, sistem sertifika deposuyla devam ediliyor");
    }
    ureq::Agent::config_builder()
        .tls_config(tls)
        .http_status_as_error(false)
        .timeout_global(Some(std::time::Duration::from_secs(30)))
        .build()
        .into()
}

/// GitLab'ın bitti saydığı pipeline durumları.
pub fn pipeline_bitti_mi(status: &str) -> bool {
    matches!(status, "success" | "failed" | "canceled" | "skipped")
}

/// SW-3.5 (0.2.8): pipeline bitti ya da iptal edildi ama koşumu hâlâ "çalışıyor": test işi yarıda
/// kalmış (iptal, makine/bellek sorunu) ve report işi hiç koşmamış. Koşum "yarıda kesildi" yapılır.
/// Dönen: kapatılan koşumlar.
pub fn yarida_kalanlari_kapat(c: &Connection, project_id: i64, pipeline_id: &str) -> Result<Vec<i64>> {
    let mut st = c.prepare("SELECT id FROM runs WHERE project_id = ?1 AND pipeline_id = ?2 AND status = 'running'")?;
    let ids: Vec<i64> = st
        .query_map(params![project_id, pipeline_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in &ids {
        crate::defterdar::recompute_run(c, *id)?;
        crate::defterdar::finish_run(c, *id, "interrupted")?;
        tracing::warn!(
            run_id = id,
            pipeline_id,
            "pipeline bitti ama koşum açıktı: yarıda kesildi olarak kapatıldı"
        );
    }
    Ok(ids)
}

/// Webhook `object_attributes.variables`: pipeline'ın kendi değişkenleri (Run pipeline formu,
/// schedule, API). Proje CI değişkenleri burada yoktur (onları GitLab her pipeline'a zaten verir).
pub fn pipeline_degiskenleri(v: &Value) -> Vec<(String, String)> {
    v["object_attributes"]["variables"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| Some((x["key"].as_str()?.to_string(), x["value"].as_str().unwrap_or("").to_string())))
                .collect()
        })
        .unwrap_or_default()
}

/// Yarıda kalan pipeline'da fix kapalı mıydı (ör. gündüz schedule'ı `ULAK_FIX=off`): değerlendirme de
/// istenmemişse fix pipeline'ı başlatılmaz.
pub fn fix_kapali_miydi(degiskenler: &[(String, String)]) -> bool {
    let al = |k: &str| degiskenler.iter().find(|(a, _)| a == k).map(|(_, v)| v.as_str());
    al("ULAK_FIX") == Some("off") && al("ULAK_DEGERLENDIR") != Some("on")
}

/// Başlatılan fix pipeline'ına aynen aktarılacak olanlar: `ULAK_*` (fix/değerlendirme ayarları ve
/// sınırları) ve `UYGULAMA_*`; fix pipeline'ının kendi anahtarları hariç.
pub fn aktarilacak_degiskenler(degiskenler: &[(String, String)]) -> Vec<(String, String)> {
    degiskenler
        .iter()
        .filter(|(k, _)| k.starts_with("ULAK_") || k.starts_with("UYGULAMA_"))
        .filter(|(k, _)| !matches!(k.as_str(), "ULAK_FIX_ONLY" | "ULAK_RUN_ID" | "ULAK_FIX_SCENARIO_ID"))
        .cloned()
        .collect()
}

/// Fix işi bu pipeline'da koştu mu (webhook `builds`: `fix` aşamasında success/failed/running olan iş).
pub fn fix_isi_kostu_mu(builds: &Value) -> bool {
    builds.as_array().is_some_and(|b| {
        b.iter()
            .any(|j| j["stage"] == "fix" && matches!(j["status"].as_str(), Some("success" | "failed" | "running" | "pending")))
    })
}

/// Yarıda kalan ve kalan senaryosu olan, fix'i henüz kendiliğinden başlatılmamış koşum: (run_id,
/// GitLab proje kimliği ya da yolu, branch). Bulunursa bir daha başlatılmasın diye işaretlenir.
pub fn otomatik_fix_adayi(c: &Connection, project_id: i64, pipeline_id: &str) -> Result<Option<(i64, String, String)>> {
    let aday: Option<(i64, Option<String>, String, String)> = c
        .query_row(
            "SELECT r.id, p.gitlab_id, p.path, r.branch FROM runs r JOIN projects p ON p.id = r.project_id
             WHERE r.project_id = ?1 AND r.pipeline_id = ?2 AND r.status = 'interrupted'
               AND r.otomatik_fix_at IS NULL AND r.failed + r.broken > 0 AND r.branch NOT LIKE 'auto-fix/%'
             ORDER BY r.id DESC LIMIT 1",
            params![project_id, pipeline_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((id, gid, path, branch)) = aday else { return Ok(None) };
    c.execute("UPDATE runs SET otomatik_fix_at = ?2 WHERE id = ?1", params![id, now()])?;
    Ok(Some((id, gid.unwrap_or(path), branch)))
}

/// SW-7.4: yalnızca fix işini çalıştıran pipeline tetikler.
/// `scenario_id` verilirse fix işi yalnızca o senaryoyu düzeltir (`ULAK_FIX_SCENARIO_ID`).
pub fn trigger_fix_pipeline(st: &AppState, project_gitlab_id: &str, git_ref: &str, run_id: i64, scenario_id: Option<i64>) -> Result<Value> {
    trigger_fix_pipeline_with(st, project_gitlab_id, git_ref, run_id, scenario_id, &[])
}

/// `ek`: yarıda kalan pipeline'dan aktarılan değişkenler (`aktarilacak_degiskenler`).
pub fn trigger_fix_pipeline_with(
    st: &AppState,
    project_gitlab_id: &str,
    git_ref: &str,
    run_id: i64,
    scenario_id: Option<i64>,
    ek: &[(String, String)],
) -> Result<Value> {
    let (Some(base), Some(token)) = (&st.cfg.gitlab_url, &st.cfg.gitlab_token) else {
        bail!("GitLab bağlantısı ayarlı değil (GITLAB_URL, GITLAB_TOKEN)");
    };
    let url = format!("{base}/api/v4/projects/{}/pipeline", urlencoding::encode(project_gitlab_id));
    let mut vars = vec![
        serde_json::json!({ "key": "ULAK_FIX_ONLY", "value": "true" }),
        serde_json::json!({ "key": "ULAK_RUN_ID", "value": run_id.to_string() }),
    ];
    if let Some(sid) = scenario_id {
        vars.push(serde_json::json!({ "key": "ULAK_FIX_SCENARIO_ID", "value": sid.to_string() }));
    }
    for (k, v) in ek {
        vars.push(serde_json::json!({ "key": k, "value": v }));
    }
    let body = serde_json::json!({ "ref": git_ref, "variables": vars });
    let secrets = st.cfg.secrets();
    let mut resp = agent()
        .post(&url)
        .header("PRIVATE-TOKEN", token.expose())
        .header("Content-Type", "application/json")
        .send(body.to_string())
        .map_err(|e| {
            let m = e.to_string();
            anyhow::anyhow!("GitLab'a ulaşılamadı: {}{}", redact(&m, &secrets), common::tls::hint(&m, CA_ENV))
        })?;
    let status = resp.status().as_u16();
    let mut text = String::new();
    resp.body_mut().as_reader().take(1 << 20).read_to_string(&mut text)?;
    if !(200..300).contains(&status) {
        tracing::warn!(servis = "gitlab", durum = status, deneme = 1, "GitLab pipeline tetiklenemedi");
        bail!("GitLab {status}: {}", redact(&crate::logging::truncate(&text, 300), &secrets));
    }
    Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
}
