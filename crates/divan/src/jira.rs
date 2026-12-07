//! SW-6.1, 6.2, 6.3: Jira (Server/Data Center REST v2) istemcisi ve otomatik eşleşme.
//!
//! - Bug açılırken DOORS numarası hem label hem açıklamada; Jira label'ı reddederse label'sız açılır.
//! - Bug açılırken ya da senaryo var olan bir bug'a bağlanırken ekran görüntüsü issue'ya eklenir.
//! - Otomatik bug açma: koşum başına üst sınır, aynı hata için tek bug, retry sonrasında,
//!   varsayılan gözlem modu (Jira'ya yazılmaz, kayıt tutulur).

use crate::ayarlar::{self, JiraSablon};
use crate::config::{redact, Config, JiraMode};
use crate::db::now;
use crate::paths::Paths;
use anyhow::{bail, Result};
use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};
use std::io::Read;

pub struct Jira {
    base: String,
    user: Option<String>,
    token: String,
    project: String,
    issue_type: String,
    match_label: Option<String>,
    secrets: Vec<String>,
    agent: ureq::Agent,
    /// bug açılınca eklenecek videonun üst sınırı (bayt); 0 = video eklenmez
    video_max: u64,
}

#[derive(Debug, Clone, Default)]
pub struct NewBug {
    pub summary: String,
    pub description: String,
    pub labels: Vec<String>,
    /// Şablondaki ve formdaki ek Jira alanları (zorunlu özel alanlar, öncelik, bileşen ...)
    pub extra: Map<String, Value>,
}

/// Jira'nın bug oluşturma ekranındaki bir alan (createmeta).
#[derive(Debug, Clone, serde::Serialize)]
pub struct FieldMeta {
    pub id: String,
    pub name: String,
    pub required: bool,
    /// schema.type: string, number, option, array, priority, user, date, version, ...
    pub kind: String,
    /// array ise öğe türü
    pub items: String,
    pub has_default: bool,
    /// (id, görünen ad)
    pub allowed: Vec<(String, String)>,
}

/// Divan'ın kendisi doldurduğu alanlar; formda ayrıca sorulmaz.
pub const SYSTEM_FIELDS: &[&str] = &[
    "project",
    "issuetype",
    "summary",
    "description",
    "reporter",
    "attachment",
    "issuelinks",
];

impl Jira {
    pub fn from_config(cfg: &Config) -> Option<Jira> {
        Some(Jira {
            base: cfg.jira_url.clone()?,
            user: cfg.jira_user.clone(),
            token: cfg.jira_token.as_ref()?.expose().to_string(),
            project: cfg.jira_project.clone()?,
            issue_type: cfg.jira_issue_type.clone(),
            match_label: cfg.jira_match_label.clone(),
            secrets: cfg.secrets(),
            agent: crate::gitlab::agent(),
            video_max: cfg.jira_video_max_mb.saturating_mul(1024 * 1024),
        })
    }

    fn auth(&self) -> String {
        match &self.user {
            // Basic: kullanıcı + API token/şifre
            Some(u) => format!("Basic {}", base64(&format!("{u}:{}", self.token))),
            // Personal Access Token
            None => format!("Bearer {}", self.token),
        }
    }

    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, Value)> {
        let url = format!("{}{path}", self.base);
        let res = match (method, body) {
            ("GET", _) => self
                .agent
                .get(&url)
                .header("Authorization", &self.auth())
                .header("Accept", "application/json")
                .call(),
            (_, b) => self
                .agent
                .post(&url)
                .header("Authorization", &self.auth())
                .header("Accept", "application/json")
                .header("Content-Type", "application/json")
                .send(b.map(|v| v.to_string()).unwrap_or_default()),
        };
        let mut r = res.map_err(|e| {
            let m = e.to_string();
            anyhow::anyhow!(
                "Jira'ya ulaşılamadı: {}{}",
                redact(&m, &self.secrets),
                common::tls::hint(&m, crate::gitlab::CA_ENV)
            )
        })?;
        let st = r.status().as_u16();
        let mut s = String::new();
        r.body_mut().as_reader().take(4 << 20).read_to_string(&mut s)?;
        Ok((
            st,
            serde_json::from_str(&s).unwrap_or(Value::String(crate::logging::truncate(&s, 500))),
        ))
    }

    /// SW-6.2: issue bilgisi (başlık, durum, tür, atanan). 404 → `bulunamadi`.
    pub fn get_issue(&self, key: &str) -> Result<IssueInfo> {
        let (st, v) = self.call(
            "GET",
            &format!(
                "/rest/api/2/issue/{}?fields=summary,status,issuetype,assignee",
                urlencoding::encode(key)
            ),
            None,
        )?;
        let mut i = IssueInfo {
            key: key.to_string(),
            fetched_at: now(),
            ..Default::default()
        };
        match st {
            200..=299 => {
                let f = &v["fields"];
                let s = |x: &Value| x.as_str().map(String::from);
                i.summary = s(&f["summary"]);
                i.status = s(&f["status"]["name"]);
                i.status_category = s(&f["status"]["statusCategory"]["key"]);
                i.issue_type = s(&f["issuetype"]["name"]);
                i.assignee = s(&f["assignee"]["displayName"]).or_else(|| s(&f["assignee"]["name"]));
            }
            404 => i.bulunamadi = true,
            401 => bail!("{TOKEN_GECERSIZ}"),
            _ => i.hata = Some(redact(&jira_error(st, &v), &self.secrets)),
        }
        Ok(i)
    }

    /// Jira bu kimliği tanımıyor mu (token geçersiz, süresi dolmuş ya da kullanıcı yanlış).
    fn token_rejected(&self) -> bool {
        matches!(self.call("GET", "/rest/api/2/myself", None), Ok((401, _)))
    }

    /// SW-6.1: bug açar; label reddedilirse label'sız tekrar dener.
    pub fn create_bug(&self, bug: &NewBug) -> Result<String> {
        let mut fields = json!({
            "project": { "key": self.project },
            "issuetype": { "name": self.issue_type },
            "summary": crate::logging::truncate(&bug.summary, 250),
            "description": bug.description,
        });
        // eşleşme label'ı (SW-6.2) önce; label reddedilirse aşağıda label'sız tekrar denenir
        let mut labels: Vec<Value> = self.match_label.iter().map(|l| Value::String(l.clone())).collect();
        labels.extend(bug.labels.iter().map(|l| Value::String(l.clone())));
        for (k, v) in &bug.extra {
            if k == "project" {
                continue;
            }
            if k == "labels" {
                // şablondaki label'lar DOORS label'larına eklenir
                labels.extend(v.as_array().cloned().unwrap_or_default());
                continue;
            }
            fields[k.as_str()] = v.clone();
        }
        if !labels.is_empty() {
            fields["labels"] = Value::Array(labels);
        }
        let (mut st, mut v) = self.call("POST", "/rest/api/2/issue", Some(&json!({ "fields": fields })))?;
        if st == 400 && v["errors"].get("labels").is_some() {
            tracing::warn!(servis = "jira", durum = st, deneme = 1, "Jira label'ı reddetti, label'sız açılıyor");
            fields.as_object_mut().unwrap().remove("labels");
            (st, v) = self.call("POST", "/rest/api/2/issue", Some(&json!({ "fields": fields })))?;
        }
        if !(200..300).contains(&st) {
            tracing::warn!(servis = "jira", durum = st, deneme = 2, "Jira bug açılamadı");
            // Jira Cloud geçersiz token'ı reddetmez, isteği anonim sayar: hata "proje yok / izin yok"
            // diye gelir. Kimlik sorulur; 401 ise asıl neden token'dır.
            if st == 401 || (v["errors"].get("project").is_some() && self.token_rejected()) {
                tracing::warn!(servis = "jira", durum = 401, "Jira kimliği reddetti");
                bail!("{TOKEN_GECERSIZ}");
            }
            bail!("{}", redact(&jira_error(st, &v), &self.secrets));
        }
        v["key"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| anyhow::anyhow!("Jira yanıtında key yok"))
    }

    /// Ekran görüntüsünü issue'ya ekler.
    pub fn attach(&self, key: &str, file_name: &str, data: &[u8]) -> Result<()> {
        let boundary = format!("divan{}", uuid::Uuid::new_v4().simple());
        let mut body = Vec::with_capacity(data.len() + 256);
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{file_name}\"\r\nContent-Type: application/octet-stream\r\n\r\n").as_bytes());
        body.extend_from_slice(data);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let mut r = self
            .agent
            .post(&format!("{}/rest/api/2/issue/{key}/attachments", self.base))
            .header("Authorization", &self.auth())
            .header("X-Atlassian-Token", "no-check")
            .header("Content-Type", &format!("multipart/form-data; boundary={boundary}"))
            .send(&body[..])
            .map_err(|e| {
                let m = e.to_string();
                anyhow::anyhow!(
                    "Jira'ya ulaşılamadı: {}{}",
                    redact(&m, &self.secrets),
                    common::tls::hint(&m, crate::gitlab::CA_ENV)
                )
            })?;
        let st = r.status().as_u16();
        let mut s = String::new();
        let _ = r.body_mut().as_reader().take(1 << 16).read_to_string(&mut s);
        if !(200..300).contains(&st) {
            tracing::warn!(servis = "jira", durum = st, deneme = 1, "Jira'ya ek yüklenemedi");
            bail!("Jira ek {st}");
        }
        Ok(())
    }

    /// Bug oluşturma ekranının alanları (zorunlu olanlar dahil). Jira 8.4+ / 9 / Cloud'daki
    /// `createmeta/{proje}/issuetypes` uçlarını, yoksa eski `createmeta?expand=` ucunu kullanır.
    pub fn field_meta(&self) -> Result<Vec<FieldMeta>> {
        let p = urlencoding::encode(&self.project).into_owned();
        let (st, v) = self.call("GET", &format!("/rest/api/2/issue/createmeta/{p}/issuetypes?maxResults=200"), None)?;
        if (200..300).contains(&st) {
            let types = v["values"].as_array().or(v["issueTypes"].as_array()).cloned().unwrap_or_default();
            let Some(t) = types
                .iter()
                .find(|t| t["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(&self.issue_type)))
            else {
                let names: Vec<&str> = types.iter().filter_map(|t| t["name"].as_str()).collect();
                bail!(
                    "Jira projesinde '{}' iş türü yok. Var olanlar: {}",
                    self.issue_type,
                    names.join(", ")
                );
            };
            let tid = t["id"].as_str().map(String::from).unwrap_or_else(|| t["id"].to_string());
            let (st, v) = self.call(
                "GET",
                &format!("/rest/api/2/issue/createmeta/{p}/issuetypes/{tid}?maxResults=500"),
                None,
            )?;
            if !(200..300).contains(&st) {
                bail!("{}", redact(&jira_error(st, &v), &self.secrets));
            }
            let list = v["values"].as_array().or(v["fields"].as_array()).cloned().unwrap_or_default();
            return Ok(list.iter().map(|f| parse_meta(f["fieldId"].as_str().unwrap_or(""), f)).collect());
        }
        // eski Jira: tek uç, alanlar nesne olarak
        let (st, v) = self.call(
            "GET",
            &format!(
                "/rest/api/2/issue/createmeta?projectKeys={p}&issuetypeNames={}&expand=projects.issuetypes.fields",
                urlencoding::encode(&self.issue_type)
            ),
            None,
        )?;
        if !(200..300).contains(&st) {
            bail!("{}", redact(&jira_error(st, &v), &self.secrets));
        }
        let fields = v["projects"][0]["issuetypes"][0]["fields"].as_object().cloned().unwrap_or_default();
        if fields.is_empty() {
            bail!(
                "Jira '{}' projesi ya da '{}' iş türü için alan bilgisi vermedi (yetki?)",
                self.project,
                self.issue_type
            );
        }
        Ok(fields.iter().map(|(k, f)| parse_meta(k, f)).collect())
    }

    /// Açık bug arama (SW-6.2): aynı issue türü, divan'ın label'ı (`JIRA_MATCH_LABEL`) ve senaryo
    /// adı. Story/task eşleşmez; etiketsiz eski bug'lar Jira aramasıyla bulunmaz (yerel parmak izi
    /// bağı sürer). Gereksinim kimlikleri label olmadığı için aranmaz.
    pub fn find_open_bug(&self, scenario: &str) -> Result<Option<String>> {
        let jql = open_bug_jql(&self.project, &self.issue_type, self.match_label.as_deref(), scenario);
        let query = format!("maxResults=1&fields=key&jql={}", urlencoding::encode(&jql));
        let (mut st, mut v) = self.call("GET", &format!("/rest/api/2/search?{query}"), None)?;
        if st == 410 {
            // Jira Cloud eski aramayı kaldırdı; Server/Data Center'da yeni uç yok
            (st, v) = self.call("GET", &format!("/rest/api/2/search/jql?{query}"), None)?;
        }
        if !(200..300).contains(&st) {
            tracing::warn!(servis = "jira", durum = st, deneme = 1, "Jira araması başarısız");
            bail!("Jira arama {st}");
        }
        Ok(v["issues"][0]["key"].as_str().map(String::from))
    }
}

fn jql_str(s: &str) -> String {
    s.replace(['"', '\\'], " ")
}

/// Açık bug JQL'i: proje, issue türü, (varsa) eşleşme label'ı, kapanmamış, özette senaryo adı.
pub fn open_bug_jql(project: &str, issue_type: &str, label: Option<&str>, scenario: &str) -> String {
    let mut jql = format!("project = \"{}\" AND issuetype = \"{}\"", jql_str(project), jql_str(issue_type));
    if let Some(l) = label {
        jql.push_str(&format!(" AND labels = \"{}\"", jql_str(l)));
    }
    jql.push_str(&format!(
        " AND statusCategory != Done AND summary ~ \"\\\"{}\\\"\" ORDER BY created DESC",
        jql_str(scenario)
    ));
    jql
}

/// Jira issue'sunun rapora yazılan bilgisi (`jira_issues` tablosu).
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct IssueInfo {
    pub key: String,
    pub summary: Option<String>,
    pub status: Option<String>,
    /// Jira `statusCategory.key`: `new` | `indeterminate` | `done`
    pub status_category: Option<String>,
    pub issue_type: Option<String>,
    pub assignee: Option<String>,
    pub bulunamadi: bool,
    pub hata: Option<String>,
    pub fetched_at: String,
}

impl IssueInfo {
    pub fn kapali(&self) -> bool {
        self.status_category.as_deref() == Some("done")
    }
    /// Rozet ve listede durum yazısı.
    pub fn durum(&self) -> String {
        if self.bulunamadi {
            "Jira'da bulunamadı".into()
        } else if self.hata.is_some() {
            "okunamadı".into()
        } else {
            self.status.clone().unwrap_or_default()
        }
    }
    /// İpucu: "Başlık · Durum · Tür · Atanan".
    pub fn ipucu(&self) -> String {
        [
            self.summary.clone(),
            Some(self.durum()).filter(|d| !d.is_empty()),
            self.issue_type.clone(),
            self.assignee.clone(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ")
    }
}

/// Koşumun son denemelerindeki tag anahtarları ve bağlı bug'lar; hiç çekilmemiş ya da `yas_dk`'dan
/// eski olanlar, en fazla `limit` tane.
pub fn issue_keys_to_refresh(c: &Connection, run_id: i64, yas_dk: i64, limit: usize) -> Result<Vec<String>> {
    let mut keys: Vec<String> = Vec::new();
    let mut ekle = |k: String| {
        if !k.is_empty() && !keys.contains(&k) {
            keys.push(k);
        }
    };
    let mut st = c.prepare("SELECT jira_keys FROM scenarios WHERE run_id = ?1 AND is_latest = 1 AND TRIM(jira_keys) <> ''")?;
    for r in st.query_map([run_id], |r| r.get::<_, String>(0))? {
        r?.split_whitespace().for_each(|k| ekle(k.to_string()));
    }
    let mut st = c.prepare(
        "SELECT DISTINCT b.jira_key FROM bug_links b JOIN scenarios s ON s.id = b.scenario_id WHERE s.run_id = ?1 AND s.is_latest = 1",
    )?;
    for r in st.query_map([run_id], |r| r.get::<_, String>(0))? {
        ekle(r?);
    }
    let sinir = (chrono::Utc::now() - chrono::Duration::minutes(yas_dk)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mut taze = c.prepare("SELECT 1 FROM jira_issues WHERE key = ?1 AND fetched_at >= ?2")?;
    let mut out = Vec::new();
    for k in keys {
        if out.len() >= limit {
            break;
        }
        if !taze.exists(params![k, sinir])? {
            out.push(k);
        }
    }
    Ok(out)
}

/// Raporun "Jira issue'ları" bölümü: bir issue ve koşumda ona bağlı senaryolar (SW-6.2).
#[derive(Debug, Clone)]
pub struct IssueOzet {
    pub key: String,
    pub bilgi: Option<IssueInfo>,
    /// (senaryo id, ad, durum)
    pub senaryolar: Vec<(i64, String, String)>,
}

impl IssueOzet {
    pub fn baslik(&self) -> String {
        self.bilgi.as_ref().and_then(|i| i.summary.clone()).unwrap_or_default()
    }
    pub fn durum(&self) -> String {
        self.bilgi.as_ref().map(|i| i.durum()).unwrap_or_default()
    }
    pub fn tur(&self) -> String {
        self.bilgi.as_ref().and_then(|i| i.issue_type.clone()).unwrap_or_default()
    }
    pub fn atanan(&self) -> String {
        self.bilgi.as_ref().and_then(|i| i.assignee.clone()).unwrap_or_default()
    }
    pub fn sinif(&self) -> &'static str {
        match &self.bilgi {
            Some(i) if i.kapali() => "kapali",
            Some(i) if i.bulunamadi => "bulunamadi",
            _ => "",
        }
    }
    /// Senaryo durumunun nokta sınıfı ve Türkçe adı.
    pub fn senaryo_durumu(&self, durum: &str) -> (&'static str, &'static str) {
        match durum {
            "passed" => ("gecti", "geçti"),
            "failed" => ("kaldi", "kaldı"),
            "broken" => ("broken", "broken"),
            "skipped" => ("diger", "atlandı"),
            _ => ("diger", "bilinmiyor"),
        }
    }
    /// Sıralama: açık / bilinmeyen önce, kapalı ve bulunamayan sonra.
    fn sira(&self) -> u8 {
        match self.sinif() {
            "" => 0,
            "kapali" => 1,
            _ => 2,
        }
    }
}

/// Koşumun son denemelerindeki Jira anahtarları (feature tag'i + bağlı bug), anahtara göre gruplu.
/// `yalniz` verilirse yalnızca o senaryolar (genel rapor: görünen ürün hataları).
pub fn kosum_issuelari(c: &Connection, run_id: i64, yalniz: Option<&[i64]>) -> Result<Vec<IssueOzet>> {
    let mut eslesme: Vec<(String, i64, String, String)> = Vec::new();
    let mut st = c.prepare("SELECT id, name, status, jira_keys FROM scenarios WHERE run_id = ?1 AND is_latest = 1 ORDER BY id")?;
    for r in st.query_map([run_id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })? {
        let (id, ad, durum, keys) = r?;
        for k in keys.split_whitespace() {
            eslesme.push((k.to_string(), id, ad.clone(), durum.clone()));
        }
    }
    let mut st = c.prepare(
        "SELECT b.jira_key, s.id, s.name, s.status FROM bug_links b JOIN scenarios s ON s.id = b.scenario_id
         WHERE s.run_id = ?1 AND s.is_latest = 1 ORDER BY b.id",
    )?;
    for r in st.query_map([run_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))? {
        eslesme.push(r?);
    }
    let mut out: Vec<IssueOzet> = Vec::new();
    for (k, id, ad, durum) in eslesme {
        if yalniz.is_some_and(|y| !y.contains(&id)) {
            continue;
        }
        let i = match out.iter().position(|o| o.key == k) {
            Some(i) => i,
            None => {
                out.push(IssueOzet {
                    key: k,
                    bilgi: None,
                    senaryolar: vec![],
                });
                out.len() - 1
            }
        };
        if !out[i].senaryolar.iter().any(|s| s.0 == id) {
            out[i].senaryolar.push((id, ad, durum));
        }
    }
    let keys: Vec<String> = out.iter().map(|o| o.key.clone()).collect();
    let mut bilgi = issues(c, &keys)?;
    for o in &mut out {
        o.bilgi = bilgi.remove(&o.key);
    }
    out.sort_by(|a, b| a.sira().cmp(&b.sira()).then_with(|| a.key.cmp(&b.key)));
    Ok(out)
}

pub fn save_issue(c: &Connection, i: &IssueInfo) -> Result<()> {
    c.execute(
        "INSERT INTO jira_issues (key, summary, status, status_category, issue_type, assignee, bulunamadi, hata, fetched_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(key) DO UPDATE SET summary = excluded.summary, status = excluded.status,
             status_category = excluded.status_category, issue_type = excluded.issue_type, assignee = excluded.assignee,
             bulunamadi = excluded.bulunamadi, hata = excluded.hata, fetched_at = excluded.fetched_at",
        params![
            i.key,
            i.summary,
            i.status,
            i.status_category,
            i.issue_type,
            i.assignee,
            i.bulunamadi as i64,
            i.hata,
            i.fetched_at
        ],
    )?;
    Ok(())
}

/// Bilinen issue bilgileri (rapor; Jira'ya gidilmez).
pub fn issues(c: &Connection, keys: &[String]) -> Result<std::collections::HashMap<String, IssueInfo>> {
    let mut out = std::collections::HashMap::new();
    let mut st = c.prepare(
        "SELECT key, summary, status, status_category, issue_type, assignee, bulunamadi, hata, fetched_at FROM jira_issues WHERE key = ?1",
    )?;
    for k in keys {
        if out.contains_key(k) {
            continue;
        }
        let i = st
            .query_row([k], |r| {
                Ok(IssueInfo {
                    key: r.get(0)?,
                    summary: r.get(1)?,
                    status: r.get(2)?,
                    status_category: r.get(3)?,
                    issue_type: r.get(4)?,
                    assignee: r.get(5)?,
                    bulunamadi: r.get::<_, i64>(6)? == 1,
                    hata: r.get(7)?,
                    fetched_at: r.get(8)?,
                })
            })
            .ok();
        if let Some(i) = i {
            out.insert(k.clone(), i);
        }
    }
    Ok(out)
}

fn base64(s: &str) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let b = s.as_bytes();
    let mut out = String::new();
    for ch in b.chunks(3) {
        let n = (ch[0] as u32) << 16 | (*ch.get(1).unwrap_or(&0) as u32) << 8 | *ch.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= ch.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn parse_meta(id: &str, f: &Value) -> FieldMeta {
    let allowed = f["allowedValues"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|o| {
                    let id = o["id"].as_str().map(String::from).unwrap_or_else(|| o["id"].to_string());
                    let name = o["name"]
                        .as_str()
                        .or(o["value"].as_str())
                        .or(o["key"].as_str())
                        .unwrap_or(&id)
                        .to_string();
                    (id, name)
                })
                .collect()
        })
        .unwrap_or_default();
    FieldMeta {
        id: id.to_string(),
        name: f["name"].as_str().unwrap_or(id).to_string(),
        required: f["required"].as_bool().unwrap_or(false),
        kind: f["schema"]["type"].as_str().unwrap_or("string").to_string(),
        items: f["schema"]["items"].as_str().unwrap_or("").to_string(),
        has_default: f["hasDefaultValue"].as_bool().unwrap_or(false),
        allowed,
    }
}

pub const TOKEN_GECERSIZ: &str = "Jira kimliği reddetti (401): JIRA_TOKEN geçersiz ya da süresi dolmuş, \
     ya da JIRA_USER yanlış. Yeni bir API token oluşturup .env içindeki JIRA_TOKEN'ı güncelleyin ve divan'ı yeniden başlatın.";

/// Jira'nın hata yanıtını okunur metne çevirir: alan bazında hatalar ve ne yapılacağı.
pub fn jira_error(st: u16, v: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(m) = v["errors"].as_object() {
        for (k, e) in m {
            parts.push(format!("{k}: {}", e.as_str().unwrap_or(&e.to_string())));
        }
    }
    if let Some(a) = v["errorMessages"].as_array() {
        parts.extend(a.iter().filter_map(|x| x.as_str().map(String::from)));
    }
    if parts.is_empty() {
        return format!("Jira {st}: {}", crate::logging::truncate(&v.to_string(), 300));
    }
    let hint = if v["errors"].get("project").is_some() {
        // alan eksiği değil: proje anahtarı ya da yetki
        " — .env içindeki JIRA_PROJECT anahtarını ve bu kullanıcının o projede issue açma iznini denetleyin."
    } else if v["errors"].as_object().is_some_and(|m| !m.is_empty()) {
        " — Eksik/yanlış alanları Admin > Ayarlar > Jira'da \"Ek alanlar\" kısmına ya da bug formuna ekleyin; alan kimlikleri ve izinli değerler aynı sayfadaki \"Jira alanlarını getir\" ile görülür."
    } else {
        ""
    };
    format!("Jira {st}: {}{hint}", parts.join("; "))
}

/// Form değerini alanın türüne göre Jira'nın beklediği JSON'a çevirir. Boş değer → None.
pub fn field_value(m: &FieldMeta, raw: &str) -> Option<Value> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let many = || raw.split(',').map(str::trim).filter(|x| !x.is_empty());
    let has_allowed = !m.allowed.is_empty();
    Some(match (m.kind.as_str(), m.items.as_str()) {
        ("array", "string") => Value::Array(many().map(|x| json!(x)).collect()),
        ("array", _) if has_allowed => Value::Array(many().map(|x| json!({ "id": x })).collect()),
        ("array", "user") => Value::Array(many().map(|x| json!({ "name": x })).collect()),
        ("array", "option") => Value::Array(many().map(|x| json!({ "value": x })).collect()),
        ("array", _) => Value::Array(many().map(|x| json!({ "name": x })).collect()),
        ("number", _) => json!(raw.replace(',', ".").parse::<f64>().ok()?),
        _ if has_allowed => json!({ "id": raw }),
        ("user", _) => json!({ "name": raw }),
        ("option", _) => json!({ "value": raw }),
        ("priority" | "version" | "component" | "resolution", _) => json!({ "name": raw }),
        _ => json!(raw),
    })
}

/// Aynı hatanın parmak izi: proje + hata mesajının ilk satırı (sayılar ve adresler atılır).
pub fn fingerprint(project_id: i64, message: &str) -> String {
    use sha2::{Digest, Sha256};
    let first = message.lines().next().unwrap_or("");
    let norm: String = first.chars().map(|c| if c.is_ascii_digit() { '#' } else { c }).collect();
    let norm = norm.split('@').next().unwrap_or("").trim().to_lowercase();
    hex::encode(&Sha256::digest(format!("{project_id}|{norm}"))[..12])
}

/// Bug metni için değerler (şablondaki `{{ad}}` yer tutucuları).
pub struct BugInput<'a> {
    pub scenario_id: i64,
    pub run_id: i64,
    pub scenario: &'a str,
    pub feature: &'a str,
    pub doors: &'a [String],
    /// senaryonun tüm tag'leri (ek kimlikler, örn. `YGÖ-12`, buradan)
    pub tags: &'a [String],
    pub message: &'a str,
    pub steps: &'a [String],
}

pub fn vars(c: &Connection, public_url: &str, b: &BugInput) -> Result<ayarlar::Vars> {
    let (proje, branch, commit, tarih): (String, String, Option<String>, String) = c.query_row(
        "SELECT p.path, r.branch, r.commit_sha, r.started_at FROM runs r JOIN projects p ON p.id = r.project_id WHERE r.id = ?1",
        [b.run_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let mut v = ayarlar::Vars::new();
    v.insert("senaryo".into(), b.scenario.to_string());
    v.insert("feature".into(), b.feature.to_string());
    v.insert("doors".into(), b.doors.join(", "));
    // önek adıyla: {{YTET}} (gereksinim), {{YGÖ}} (ek kimlik); yalnızca metne yazılır, label olmaz
    let o = common::kimlik::gecerli();
    v.insert(o.gereksinim_adi(), b.doors.join(", "));
    for (onek, ids) in o.ek.iter().zip(o.ek_kimlikler(b.tags)) {
        v.insert(common::kimlik::ad(onek), ids.join(", "));
    }
    v.insert("hata".into(), crate::logging::truncate(b.message, 2000));
    v.insert(
        "hata_ilk_satir".into(),
        crate::logging::truncate(b.message.lines().next().unwrap_or(""), 120),
    );
    v.insert(
        "adimlar".into(),
        b.steps.iter().map(|s| format!("# {s}")).collect::<Vec<_>>().join("\n"),
    );
    v.insert("rapor".into(), format!("{public_url}/scenarios/{}", b.scenario_id));
    v.insert("kosum_rapor".into(), format!("{public_url}/runs/{}", b.run_id));
    v.insert("proje".into(), proje);
    v.insert("branch".into(), branch);
    v.insert("commit".into(), commit.map(|c| c.chars().take(8).collect()).unwrap_or_default());
    v.insert("kosum".into(), b.run_id.to_string());
    v.insert("tarih".into(), tarih.chars().take(16).collect::<String>().replace('T', " "));
    Ok(v)
}

/// Şablondan bug: özet, açıklama ve ek alanlar. Gereksinim/ek kimlikler label olmaz; yalnızca
/// yer tutucuyla metne yazılır.
pub fn build_bug(t: &JiraSablon, vars: &ayarlar::Vars) -> Result<NewBug> {
    let extra = match ayarlar::fill_json(&Value::Object(ayarlar::extra_fields(&t.alanlar)?), vars) {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    Ok(NewBug {
        summary: ayarlar::fill(&t.ozet, vars).lines().next().unwrap_or("").trim().to_string(),
        description: ayarlar::fill(&t.aciklama, vars),
        labels: vec![],
        extra,
    })
}

fn top_steps(c: &Connection, sid: i64) -> Result<Vec<String>> {
    Ok(crate::queries::steps(c, sid)?
        .into_iter()
        .filter(|s| s.depth == 0)
        .map(|s| s.name)
        .collect())
}

struct Failed {
    id: i64,
    project_id: i64,
    key: String,
    name: String,
    feature: String,
    doors: Vec<String>,
    tags: Vec<String>,
    jira_tags: Vec<String>,
    message: String,
    attempt: i64,
    category: Option<String>,
}

fn failed_scenarios(c: &Connection, run_id: i64) -> Result<Vec<Failed>> {
    let mut st = c.prepare(
        "SELECT id, project_id, scenario_key, name, COALESCE(feature, ''), doors_ids, jira_keys, COALESCE(message, ''), attempt, triage_category, tags
         FROM scenarios WHERE run_id = ?1 AND is_latest = 1 AND status = 'failed' ORDER BY id",
    )?;
    let rows = st.query_map([run_id], |r| {
        Ok(Failed {
            id: r.get(0)?,
            project_id: r.get(1)?,
            key: r.get(2)?,
            name: r.get(3)?,
            feature: r.get(4)?,
            doors: r.get::<_, String>(5)?.split_whitespace().map(String::from).collect(),
            jira_tags: r.get::<_, String>(6)?.split_whitespace().map(String::from).collect(),
            message: r.get(7)?,
            attempt: r.get(8)?,
            category: r.get(9)?,
            tags: r.get::<_, String>(10)?.split_whitespace().map(String::from).collect(),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn link(c: &Connection, f: &Failed, key: &str, source: &str, fp: Option<&str>) -> Result<bool> {
    Ok(c.execute(
        "INSERT OR IGNORE INTO bug_links (scenario_id, project_id, scenario_key, jira_key, source, fingerprint, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![f.id, f.project_id, f.key, key, source, fp, now()],
    )? > 0)
}

fn record(c: &Connection, run_id: i64, sid: Option<i64>, action: &str, fp: Option<&str>, key: Option<&str>, detail: &str) -> Result<()> {
    c.execute(
        "INSERT INTO jira_actions (run_id, scenario_id, action, fingerprint, jira_key, detail, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![run_id, sid, action, fp, key, crate::logging::truncate(detail, 500), now()],
    )?;
    Ok(())
}

fn screenshot(c: &Connection, paths: &Paths, sid: i64) -> Option<(String, Vec<u8>)> {
    let a = crate::queries::first_screenshot(c, sid).ok()??;
    let data = std::fs::read(paths.attachment(a.run_id, &a.source)).ok()?;
    Some((format!("ekran-{sid}.png"), data))
}

/// Senaryonun ilk (silinmemiş) videosu. Sınırı aşarsa eklenmez: `Err(boyut)`.
fn video(c: &Connection, paths: &Paths, sid: i64, max: u64) -> Option<Result<(String, Vec<u8>), u64>> {
    if max == 0 {
        return None;
    }
    let (run_id, source): (i64, String) = c
        .query_row(
            "SELECT run_id, source FROM attachments WHERE scenario_id = ?1 AND mime LIKE 'video/%' AND deleted_at IS NULL ORDER BY id LIMIT 1",
            [sid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()?;
    let yol = paths.attachment(run_id, &source);
    let boyut = std::fs::metadata(&yol).ok()?.len();
    if boyut > max {
        return Some(Err(boyut));
    }
    let uzanti = std::path::Path::new(&source).extension().and_then(|e| e.to_str()).unwrap_or("mp4");
    Some(Ok((format!("video-{sid}.{uzanti}"), std::fs::read(&yol).ok()?)))
}

#[derive(Debug, Default, PartialEq)]
pub struct MatchReport {
    pub linked_by_tag: usize,
    pub matched: usize,
    pub created: usize,
    pub would_create: usize,
    pub skipped_cap: usize,
}

/// SW-6.2 + SW-6.3: koşum bittikten sonra çalışır. `jira` None ise yalnızca tag eşleşmesi yapılır.
pub fn process_run(
    c: &Connection,
    paths: &Paths,
    cfg: &Config,
    sablon: &JiraSablon,
    jira: Option<&Jira>,
    run_id: i64,
) -> Result<MatchReport> {
    let mut rep = MatchReport::default();
    let failed = failed_scenarios(c, run_id)?;
    let mut created_this_run = 0usize;
    for f in &failed {
        // 1) @JIRA-ABC-12 tag'i: doğrudan bağla
        let mut has = false;
        for k in &f.jira_tags {
            if link(c, f, k, "tag", None)? {
                rep.linked_by_tag += 1;
                tracing::info!(run_id, senaryo_id = f.id, issue = %k, "Jira bug'ı eşleşti");
            }
            has = true;
        }
        let existing: i64 = c.query_row("SELECT COUNT(*) FROM bug_links WHERE scenario_id = ?1", [f.id], |r| r.get(0))?;
        if has || existing > 0 {
            continue;
        }
        let fp = fingerprint(f.project_id, &f.message);
        // aynı hata için daha önce açılmış/bağlanmış bug
        let prev: Option<String> = c
            .query_row(
                "SELECT jira_key FROM bug_links WHERE project_id = ?1 AND fingerprint = ?2 ORDER BY id DESC LIMIT 1",
                params![f.project_id, fp],
                |r| r.get(0),
            )
            .ok();
        if let Some(k) = prev {
            link(c, f, &k, "eslesme", Some(&fp))?;
            record(c, run_id, Some(f.id), "eslesti", Some(&fp), Some(&k), "aynı hata parmak izi")?;
            rep.matched += 1;
            continue;
        }
        // 2) Jira'da açık bug ara (Jira bağlıysa; değilse yalnızca taslak hazırlanabilir)
        if let Some(j) = jira {
            match j.find_open_bug(&f.name) {
                Ok(Some(k)) => {
                    link(c, f, &k, "eslesme", Some(&fp))?;
                    record(c, run_id, Some(f.id), "eslesti", Some(&fp), Some(&k), "Jira araması")?;
                    tracing::info!(run_id, senaryo_id = f.id, issue = %k, "Jira bug'ı eşleşti");
                    if let Some((n, d)) = screenshot(c, paths, f.id) {
                        if let Err(e) = j.attach(&k, &n, &d) {
                            tracing::warn!(servis = "jira", hata = %e, "ekran görüntüsü eklenemedi");
                        }
                    }
                    rep.matched += 1;
                    continue;
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(servis = "jira", run_id, hata = %e, "Jira eşleşmesi yapılamadı");
                    // gözlem modunda taslağı bir insan inceleyecek: Jira'ya ulaşılamasa da hazırlanır
                    if cfg.jira_mode != JiraMode::Observe {
                        continue;
                    }
                }
            }
        }
        // 3) Otomatik bug açma (SW-6.3)
        if cfg.jira_mode == JiraMode::Off {
            continue;
        }
        if f.category.as_deref().is_some_and(|c| c != "urun") {
            continue; // yalnızca ürün hatası (triage yoksa failed = ürün)
        }
        if cfg.jira_require_retry && f.attempt < 2 {
            continue; // retry sonrasında
        }
        let dup: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM jira_actions WHERE fingerprint = ?1 AND action IN ('acildi', 'acilacakti') AND run_id = ?2)",
            params![fp, run_id],
            |r| r.get(0),
        )?;
        if dup {
            continue; // aynı koşumda aynı hata için tek bug
        }
        if created_this_run >= cfg.jira_max_per_run {
            rep.skipped_cap += 1;
            continue;
        }
        created_this_run += 1;
        let steps = top_steps(c, f.id)?;
        let input = BugInput {
            scenario_id: f.id,
            run_id,
            scenario: &f.name,
            feature: &f.feature,
            doors: &f.doors,
            tags: &f.tags,
            message: &f.message,
            steps: &steps,
        };
        let bug = match build_bug(sablon, &vars(c, &cfg.public_url, &input)?) {
            Ok(b) => b,
            Err(e) => {
                record(c, run_id, Some(f.id), "hata", Some(&fp), None, &e.to_string())?;
                continue;
            }
        };
        if cfg.jira_mode == JiraMode::Observe {
            // taslak: admin göz atıp tek tıkla açar (ya da düzenleyip açar, yok sayar)
            let draft = create_draft(
                c,
                run_id,
                f.id,
                Some(&fp),
                "kural",
                &format!("{}. denemede de kaldı", f.attempt),
                &bug,
            )?;
            record(c, run_id, Some(f.id), "acilacakti", Some(&fp), None, &bug.summary)?;
            tracing::info!(run_id, senaryo_id = f.id, taslak = draft.unwrap_or(0), ozet = %bug.summary, "Jira bug taslağı hazırlandı (gözlem modu)");
            rep.would_create += 1;
            continue;
        }
        let Some(j) = jira else { continue };
        match j.create_bug(&bug) {
            Ok(k) => {
                link(c, f, &k, "otomatik", Some(&fp))?;
                record(c, run_id, Some(f.id), "acildi", Some(&fp), Some(&k), &bug.summary)?;
                tracing::info!(run_id, senaryo_id = f.id, issue = %k, "Jira bug'ı açıldı");
                if let Some((n, d)) = screenshot(c, paths, f.id) {
                    if let Err(e) = j.attach(&k, &n, &d) {
                        tracing::warn!(servis = "jira", hata = %e, "ekran görüntüsü eklenemedi");
                    }
                }
                rep.created += 1;
            }
            Err(e) => {
                record(c, run_id, Some(f.id), "hata", Some(&fp), None, &e.to_string())?;
            }
        }
    }
    Ok(rep)
}

/// Bug formunun ilk hali: şablondan doldurulmuş özet, açıklama ve ek alanlar.
pub fn draft_for_scenario(c: &Connection, cfg: &Config, sablon: &JiraSablon, sid: i64) -> Result<NewBug> {
    let s = crate::queries::scenario(c, sid)?.ok_or_else(|| anyhow::anyhow!("senaryo yok"))?;
    let steps = top_steps(c, sid)?;
    let input = BugInput {
        scenario_id: sid,
        run_id: s.run_id,
        scenario: &s.name,
        feature: s.feature.as_deref().unwrap_or(""),
        doors: &s.doors_ids,
        tags: &s.tags,
        message: s.message.as_deref().unwrap_or(""),
        steps: &steps,
    };
    build_bug(sablon, &vars(c, &cfg.public_url, &input)?)
}

/// Admin: tek senaryo için bug aç (gözlem modundan bağımsız). `bug` formdan gelir.
pub fn create_for_scenario(c: &Connection, paths: &Paths, j: &Jira, sid: i64, bug: &NewBug) -> Result<String> {
    let s = crate::queries::scenario(c, sid)?.ok_or_else(|| anyhow::anyhow!("senaryo yok"))?;
    let k = j.create_bug(bug)?;
    let fp = fingerprint(s.project_id, s.message.as_deref().unwrap_or(""));
    c.execute(
        "INSERT OR IGNORE INTO bug_links (scenario_id, project_id, scenario_key, jira_key, source, fingerprint, created_at) VALUES (?1, ?2, ?3, ?4, 'admin', ?5, ?6)",
        params![sid, s.project_id, s.scenario_key, k, fp, now()],
    )?;
    record(c, s.run_id, Some(sid), "acildi", Some(&fp), Some(&k), &bug.summary)?;
    tracing::info!(run_id = s.run_id, senaryo_id = sid, issue = %k, "Jira bug'ı açıldı");
    if let Some((n, d)) = screenshot(c, paths, sid) {
        let _ = j.attach(&k, &n, &d);
    }
    // video yalnızca yeni açılan bug'a (eşleşmede her gece eklenip birikmesin)
    match video(c, paths, sid, j.video_max) {
        Some(Ok((n, d))) => {
            if j.attach(&k, &n, &d).is_ok() {
                tracing::info!(issue = %k, boyut = d.len(), "video Jira bug'ına eklendi");
            }
        }
        Some(Err(boyut)) => tracing::info!(
            issue = %k,
            boyut_mb = boyut / (1024 * 1024),
            sinir_mb = j.video_max / (1024 * 1024),
            "video Jira'ya eklenmedi: sınırdan büyük (JIRA_VIDEO_MAX_MB); raporda duruyor"
        ),
        None => {}
    }
    Ok(k)
}

/// Girilen issue anahtarı (`abc-123`, ` ABC-123 `, `@ABC-123`, `.../browse/ABC-123`) → `ABC-123`.
pub fn issue_anahtari(girdi: &str) -> Option<String> {
    let s = girdi.trim().trim_start_matches('@');
    let s = s.rsplit('/').next().unwrap_or(s).trim().to_uppercase();
    let (proje, no) = s.rsplit_once('-')?;
    let proje_gecerli =
        proje.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) && proje.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    (proje_gecerli && !no.is_empty() && no.chars().all(|c| c.is_ascii_digit())).then_some(s)
}

/// Admin: senaryoyu var olan bir issue'ya elle bağlar (SW-6.2). Hata mesajının parmak izi de saklanır;
/// sonraki koşumlarda aynı hatayla kalan senaryolar (`process_run`, "aynı hata parmak izi") bu issue'ya
/// kendiliğinden bağlanır. Mesajı olmayan (geçen) senaryoda parmak izi tutulmaz: boş mesaj her şeyle eşleşirdi.
/// Dönen: yeni bağ kuruldu mu (zaten bağlıysa false).
pub fn link_manual(c: &Connection, sid: i64, key: &str) -> Result<bool> {
    let s = crate::queries::scenario(c, sid)?.ok_or_else(|| anyhow::anyhow!("senaryo yok"))?;
    let msg = s.message.as_deref().unwrap_or("");
    let fp = (!msg.trim().is_empty()).then(|| fingerprint(s.project_id, msg));
    let yeni = c.execute(
        "INSERT OR IGNORE INTO bug_links (scenario_id, project_id, scenario_key, jira_key, source, fingerprint, created_at) VALUES (?1, ?2, ?3, ?4, 'elle', ?5, ?6)",
        params![sid, s.project_id, s.scenario_key, key, fp, now()],
    )? > 0;
    if yeni {
        record(c, s.run_id, Some(sid), "baglandi", fp.as_deref(), Some(key), "admin elle bağladı")?;
        tracing::info!(run_id = s.run_id, senaryo_id = sid, issue = %key, "Jira issue'suna elle bağlandı");
    }
    Ok(yeni)
}

/// Admin: bağı kaldırır. Yanlış bağ sonraki koşumlarda geri gelmesin diye aynı issue'nun bu hataya ait
/// eski bağlarının parmak izi de silinir (geçmiş koşumlardaki bağ görünmeye devam eder).
pub fn unlink(c: &Connection, sid: i64, key: &str) -> Result<bool> {
    let s = crate::queries::scenario(c, sid)?.ok_or_else(|| anyhow::anyhow!("senaryo yok"))?;
    let fp: Option<String> = c
        .query_row(
            "SELECT fingerprint FROM bug_links WHERE scenario_id = ?1 AND jira_key = ?2",
            params![sid, key],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    let silindi = c.execute("DELETE FROM bug_links WHERE scenario_id = ?1 AND jira_key = ?2", params![sid, key])? > 0;
    if let Some(fp) = &fp {
        c.execute(
            "UPDATE bug_links SET fingerprint = NULL WHERE project_id = ?1 AND jira_key = ?2 AND fingerprint = ?3",
            params![s.project_id, key, fp],
        )?;
    }
    if silindi {
        record(
            c,
            s.run_id,
            Some(sid),
            "bag_kaldirildi",
            fp.as_deref(),
            Some(key),
            "admin bağı kaldırdı",
        )?;
        tracing::info!(run_id = s.run_id, senaryo_id = sid, issue = %key, "Jira bağı kaldırıldı");
    }
    Ok(silindi)
}

// ---------------------------------------------------------------------------------------------
// Bug taslakları: Jira'ya yazılmadan hazırlanır, admin tek tıkla açar (SW-6.3)

#[derive(Debug, Clone)]
pub struct Draft {
    pub id: i64,
    pub run_id: i64,
    pub scenario_id: i64,
    pub scenario_name: String,
    pub source: String,
    pub reason: Option<String>,
    pub summary: String,
    pub description: String,
    pub labels: Vec<String>,
    pub fields: Map<String, Value>,
    pub status: String,
    pub jira_key: Option<String>,
    pub created_at: String,
}

impl Draft {
    pub fn pending(&self) -> bool {
        self.status == "bekliyor"
    }
    pub fn status_label(&self) -> &'static str {
        match self.status.as_str() {
            "bekliyor" => "onay bekliyor",
            "acildi" => "açıldı",
            _ => "yok sayıldı",
        }
    }
    pub fn source_label(&self) -> &'static str {
        if self.source == "opencode" {
            "OpenCode: ürün hatası"
        } else {
            "kural: ürün hatası"
        }
    }
    pub fn fields_text(&self) -> String {
        if self.fields.is_empty() {
            String::new()
        } else {
            serde_json::to_string(&self.fields).unwrap_or_default()
        }
    }
    pub fn bug(&self) -> NewBug {
        NewBug {
            summary: self.summary.clone(),
            description: self.description.clone(),
            labels: self.labels.clone(),
            extra: self.fields.clone(),
        }
    }
}

/// Taslak oluşturur. Senaryonun bağlı bug'ı varsa ya da aynı projede aynı hata (parmak izi) ya da aynı
/// senaryo için bekleyen bir taslak varsa yenisi açılmaz (her gece aynı taslak birikmesin).
pub fn create_draft(
    c: &Connection,
    run_id: i64,
    sid: i64,
    fp: Option<&str>,
    source: &str,
    reason: &str,
    bug: &NewBug,
) -> Result<Option<i64>> {
    let (project_id, key): (i64, String) = c.query_row("SELECT project_id, scenario_key FROM scenarios WHERE id = ?1", [sid], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?;
    let linked: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM bug_links WHERE scenario_id = ?1)", [sid], |r| r.get(0))?;
    let pending: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM bug_taslaklari WHERE project_id = ?1 AND status = 'bekliyor'
                       AND (scenario_key = ?2 OR (?3 IS NOT NULL AND fingerprint = ?3)))",
        params![project_id, key, fp],
        |r| r.get(0),
    )?;
    if linked || pending {
        return Ok(None);
    }
    let t = now();
    c.execute(
        "INSERT INTO bug_taslaklari (run_id, scenario_id, project_id, scenario_key, fingerprint, source, reason, summary, description,
                                     labels, fields, status, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'bekliyor', ?12, ?12)",
        params![
            run_id,
            sid,
            project_id,
            key,
            fp,
            source,
            crate::logging::truncate(reason, 500),
            crate::logging::truncate(&bug.summary, 250),
            bug.description,
            serde_json::to_string(&bug.labels)?,
            serde_json::to_string(&bug.extra)?,
            t
        ],
    )?;
    Ok(Some(c.last_insert_rowid()))
}

/// OpenCode ürün hatası dedi: şablondan taslak (koşum sonrası kural bunu göremez, fix işi daha sonra gelir).
pub fn draft_from_opencode(c: &Connection, cfg: &Config, sablon: &JiraSablon, sid: i64, reason: &str) -> Result<Option<i64>> {
    if cfg.jira_mode == JiraMode::Off {
        return Ok(None);
    }
    let (run_id, project_id, message): (i64, i64, Option<String>) =
        c.query_row("SELECT run_id, project_id, message FROM scenarios WHERE id = ?1", [sid], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    let fp = fingerprint(project_id, message.as_deref().unwrap_or(""));
    let bug = draft_for_scenario(c, cfg, sablon, sid)?;
    let id = create_draft(c, run_id, sid, Some(&fp), "opencode", reason, &bug)?;
    if let Some(id) = id {
        tracing::info!(
            run_id,
            senaryo_id = sid,
            taslak = id,
            "Jira bug taslağı hazırlandı (OpenCode: ürün hatası)"
        );
    }
    Ok(id)
}

const DRAFT_COLS: &str = "d.id, d.run_id, d.scenario_id, s.name, d.source, d.reason, d.summary, d.description, d.labels, d.fields,
     d.status, d.jira_key, d.created_at";

fn draft_row(r: &rusqlite::Row) -> rusqlite::Result<Draft> {
    Ok(Draft {
        id: r.get(0)?,
        run_id: r.get(1)?,
        scenario_id: r.get(2)?,
        scenario_name: r.get(3)?,
        source: r.get(4)?,
        reason: r.get(5)?,
        summary: r.get(6)?,
        description: r.get(7)?,
        labels: serde_json::from_str(&r.get::<_, String>(8)?).unwrap_or_default(),
        fields: serde_json::from_str(&r.get::<_, String>(9)?).unwrap_or_default(),
        status: r.get(10)?,
        jira_key: r.get(11)?,
        created_at: r.get(12)?,
    })
}

fn drafts_where(c: &Connection, cond: &str, p: impl rusqlite::Params) -> Result<Vec<Draft>> {
    let mut st = c.prepare(&format!(
        "SELECT {DRAFT_COLS} FROM bug_taslaklari d JOIN scenarios s ON s.id = d.scenario_id WHERE {cond} ORDER BY d.id DESC LIMIT 200"
    ))?;
    let rows = st.query_map(p, draft_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn draft(c: &Connection, id: i64) -> Result<Option<Draft>> {
    Ok(drafts_where(c, "d.id = ?1", [id])?.into_iter().next())
}
pub fn drafts_for_run(c: &Connection, run_id: i64) -> Result<Vec<Draft>> {
    drafts_where(c, "d.run_id = ?1", [run_id])
}
/// Senaryonun (aynı scenario_key, aynı proje) bekleyen ve son taslakları.
pub fn drafts_for_scenario(c: &Connection, sid: i64) -> Result<Vec<Draft>> {
    drafts_where(
        c,
        "d.project_id = (SELECT project_id FROM scenarios WHERE id = ?1) AND d.scenario_key = (SELECT scenario_key FROM scenarios WHERE id = ?1)",
        [sid],
    )
}
pub fn pending_drafts(c: &Connection) -> Result<Vec<Draft>> {
    drafts_where(c, "d.status = 'bekliyor'", [])
}

/// Taslağı Jira'da açar (`bug` verilirse düzenlenmiş hali). Bekleyen taslak değilse hata.
pub fn open_draft(c: &Connection, paths: &Paths, j: &Jira, id: i64, bug: Option<&NewBug>) -> Result<String> {
    let d = draft(c, id)?.ok_or_else(|| anyhow::anyhow!("taslak yok"))?;
    if !d.pending() {
        bail!("Bu taslak zaten {}", d.status_label());
    }
    let bug = bug.cloned().unwrap_or_else(|| d.bug());
    let k = create_for_scenario(c, paths, j, d.scenario_id, &bug)?;
    mark_draft(c, id, "acildi", Some(&k))?;
    Ok(k)
}

pub fn mark_draft(c: &Connection, id: i64, status: &str, key: Option<&str>) -> Result<()> {
    c.execute(
        "UPDATE bug_taslaklari SET status = ?2, jira_key = COALESCE(?3, jira_key), updated_at = ?4 WHERE id = ?1",
        params![id, status, key, now()],
    )?;
    tracing::info!(
        taslak = id,
        durum = status,
        issue = key.unwrap_or(""),
        "Jira bug taslağı güncellendi"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sw_6_2_elle_girilen_issue_anahtari() {
        assert_eq!(issue_anahtari(" abc-123 ").as_deref(), Some("ABC-123"));
        assert_eq!(issue_anahtari("@STAJ-7").as_deref(), Some("STAJ-7"));
        assert_eq!(issue_anahtari("https://jira.sirket/browse/PRJ_2-45").as_deref(), Some("PRJ_2-45"));
        for k in ["", "ABC", "ABC-", "-12", "1AB-3", "AB-12x", "A B-1"] {
            assert_eq!(issue_anahtari(k), None, "{k}");
        }
    }

    #[test]
    fn test_sw_6_1_base64_and_fingerprint() {
        assert_eq!(base64("kullanici:sifre"), "a3VsbGFuaWNpOnNpZnJl");
        assert_eq!(base64("ab"), "YWI=");
        assert_eq!(fingerprint(1, "Timeout after 30 s\nat x"), fingerprint(1, "Timeout after 45 s"));
        assert_ne!(fingerprint(1, "a"), fingerprint(2, "a"));
    }

    #[test]
    fn test_sw_6_2_acik_bug_jql_tur_ve_label() {
        let j = open_bug_jql("STAJ", "Bug", Some("divan"), "Yanlış \"şifre\"");
        assert_eq!(
            j,
            "project = \"STAJ\" AND issuetype = \"Bug\" AND labels = \"divan\" AND statusCategory != Done AND summary ~ \"\\\"Yanlış  şifre \\\"\" ORDER BY created DESC"
        );
        assert!(!open_bug_jql("STAJ", "Hata", None, "x").contains("labels"), "JIRA_MATCH_LABEL=off");
    }

    #[test]
    fn test_sw_6_1_gereksinim_yalnizca_aciklamada_label_yok() {
        let mut v = ayarlar::Vars::new();
        v.insert("senaryo".into(), "Giriş".to_string());
        v.insert("doors".into(), "YTET_1003".to_string());
        v.insert("YTET".into(), "YTET_1003".to_string());
        v.insert("YGÖ".into(), "YGÖ-12, YGÖ-40".to_string());
        v.insert("hata_ilk_satir".into(), "expected x".to_string());
        let mut t = JiraSablon::default();
        let b = build_bug(&t, &v).unwrap();
        assert!(b.labels.is_empty(), "gereksinim kimlikleri label olmaz");
        assert!(b.description.contains("Gereksinim: YTET_1003"));
        assert_eq!(b.summary, "[Otomasyon] Giriş: expected x");
        t.aciklama = "YTET: {{YTET}}\nBağlı: {{YGÖ}}".into();
        t.alanlar = r#"{"priority": {"name": "Major"}, "customfield_10200": "{{senaryo}}"}"#.into();
        let b = build_bug(&t, &v).unwrap();
        assert_eq!(b.description, "YTET: YTET_1003\nBağlı: YGÖ-12, YGÖ-40");
        assert!(b.labels.is_empty());
        assert_eq!(b.extra["customfield_10200"], "Giriş");
    }

    #[test]
    fn test_sw_6_1_field_values_by_schema() {
        let m = |kind: &str, items: &str, allowed: &[(&str, &str)]| FieldMeta {
            id: "f".into(),
            name: "F".into(),
            required: true,
            kind: kind.into(),
            items: items.into(),
            has_default: false,
            allowed: allowed.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(),
        };
        assert_eq!(
            field_value(&m("option", "", &[("10", "Yazılım")]), "10").unwrap(),
            json!({"id": "10"})
        );
        assert_eq!(field_value(&m("option", "", &[]), "Yazılım").unwrap(), json!({"value": "Yazılım"}));
        assert_eq!(
            field_value(&m("array", "component", &[("1", "A"), ("2", "B")]), "1, 2").unwrap(),
            json!([{"id": "1"}, {"id": "2"}])
        );
        assert_eq!(field_value(&m("array", "string", &[]), "a, b").unwrap(), json!(["a", "b"]));
        assert_eq!(field_value(&m("number", "", &[]), "2,5").unwrap(), json!(2.5));
        assert_eq!(field_value(&m("user", "", &[]), "ali").unwrap(), json!({"name": "ali"}));
        assert_eq!(field_value(&m("priority", "", &[]), "Major").unwrap(), json!({"name": "Major"}));
        assert_eq!(field_value(&m("string", "", &[]), "  "), None);
        let e = jira_error(
            400,
            &json!({"errorMessages": [], "errors": {"customfield_10200": "Faz is required."}}),
        );
        assert!(e.contains("customfield_10200: Faz is required.") && e.contains("Ek alanlar"), "{e}");
        // proje hatası alan eksiği değildir: "Ek alanlar" yönlendirmesi yanıltır
        let e = jira_error(
            400,
            &json!({"errorMessages": [], "errors": {"project": "The target project doesn't exist or you don't have permission to create issues in it."}}),
        );
        assert!(e.contains("JIRA_PROJECT") && !e.contains("Ek alanlar"), "{e}");
    }
}
