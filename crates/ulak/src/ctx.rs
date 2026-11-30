//! Ortak bağlam: sunucu adresi, token, durum klasörü, GitLab CI değişkenleri, çıktı satırları.

use common::api::CiInfo;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};

static RUN_ID: AtomicI64 = AtomicI64::new(0);

pub fn set_run_id(id: i64) {
    RUN_ID.store(id, Ordering::Relaxed);
}

/// SW-10.7: CI çıktısına kısa satırlar; her satırda aynı run_id.
pub fn say(msg: impl AsRef<str>) {
    let id = RUN_ID.load(Ordering::Relaxed);
    if id > 0 {
        println!("[ulak run_id={id}] {}", msg.as_ref());
    } else {
        println!("[ulak] {}", msg.as_ref());
    }
}

pub fn env(name: &str) -> Option<String> {
    let temiz = |v: String| Some(v.trim().to_string()).filter(|v| !v.is_empty());
    if let Ok(v) = std::env::var(name) {
        return temiz(v);
    }
    // Ad toleransı: `ulak-fix-max`, `Ulak_Fix_Max` gibi yazımlar da okunur (bir kez uyarılır);
    // GitLab değişken adında tireye izin vermez ama .gitlab-ci.yml ya da runner ortamında olabilir.
    let (ad, v) = std::env::vars().find(|(k, _)| k != name && k.to_uppercase().replace('-', "_") == name)?;
    uyar_bir_kez(&ad, || {
        format!("UYARI: {ad:?} değişkeni {name} olarak okundu; adı {name} olarak düzeltin")
    });
    temiz(v)
}

fn uyar_bir_kez(anahtar: &str, mesaj: impl FnOnce() -> String) {
    static UYARILAN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let mut u = UYARILAN.lock().unwrap_or_else(|e| e.into_inner());
    if !u.iter().any(|x| x == anahtar) {
        u.push(anahtar.to_string());
        drop(u);
        say(mesaj());
    }
}

/// Üst sınır ayarı (`ULAK_DEGERLENDIR_MAX`, `ULAK_FIX_MAX`): verilmezse sınırsız (`None`). Değer ve
/// logda gösterilecek açıklama döner; sayı değilse uyarı + sınırsız.
pub fn sinir_ayari(name: &str) -> (Option<usize>, String) {
    match env(name) {
        None => (None, "sınırsız (varsayılan)".into()),
        Some(v) => match v.parse::<usize>() {
            Ok(n) => (Some(n), format!("{n} (CI değişkeni)")),
            Err(_) => {
                say(format!("UYARI: {name}={v:?} sayı değil; sınırsız kullanılıyor"));
                (None, "sınırsız (değişken geçersiz)".into())
            }
        },
    }
}

/// Sayı ayarı ve nereden geldiği (logda gösterilir). Değişken var ama sayı değilse uyarı verilir,
/// varsayılan kullanılır; böylece "değişkeni görmedi mi?" sorusu logdan cevaplanır.
pub fn sayi_ayari(name: &str, default: u64) -> (u64, &'static str) {
    match env(name) {
        None => (default, "varsayılan"),
        Some(v) => match v.parse::<u64>() {
            Ok(n) => (n, "CI değişkeni"),
            Err(_) => {
                say(format!("UYARI: {name}={v:?} sayı değil; varsayılan {default} kullanılıyor"));
                (default, "varsayılan; değişken geçersiz")
            }
        },
    }
}

pub fn env_or(name: &str, default: &str) -> String {
    env(name).unwrap_or_else(|| default.to_string())
}

pub struct Ctx {
    pub server: String,
    pub token: String,
    pub project_dir: PathBuf,
    pub state_dir: PathBuf,
    pub results_dir: PathBuf,
}

impl Ctx {
    pub fn from_env() -> Ctx {
        let project_dir = env("ULAK_PROJECT_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| ".".into()));
        let state_dir = env("ULAK_STATE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| project_dir.join(".ulak"));
        let results_dir = env("ULAK_RESULTS_DIR")
            .map(|p| {
                let p = PathBuf::from(p);
                if p.is_absolute() {
                    p
                } else {
                    project_dir.join(p)
                }
            })
            .unwrap_or_else(|| project_dir.join("target").join("allure-results"));
        Ctx {
            server: env_or("ULAK_SERVER", "http://127.0.0.1:8080"),
            token: env("CI_API_TOKEN").unwrap_or_default(),
            project_dir,
            state_dir,
            results_dir,
        }
    }

    pub fn client(&self) -> crate::client::Client {
        crate::client::Client::new(&self.server, &self.token)
    }

    pub fn run_file(&self) -> PathBuf {
        self.state_dir.join("run.json")
    }
    pub fn stop_file(&self) -> PathBuf {
        self.state_dir.join("stop")
    }
    pub fn queue_dir(&self) -> PathBuf {
        self.state_dir.join("queue")
    }
    /// Koşum test işinde gönderilip bitirildi (`ulak start`); report işi tekrar yapmaz.
    pub fn kapandi_file(&self) -> PathBuf {
        self.state_dir.join("kapandi")
    }
    pub fn dotenv_file(&self) -> PathBuf {
        self.project_dir.join("ulak.env")
    }
    /// Cucumber canlı olay eklentisinin yazdığı dosya (JSON lines).
    pub fn live_events_file(&self) -> PathBuf {
        match env("ULAK_CANLI_DOSYA") {
            Some(p) if PathBuf::from(&p).is_absolute() => PathBuf::from(p),
            Some(p) => self.project_dir.join(p),
            None => self.project_dir.join("target").join("ulak-canli").join("olaylar.jsonl"),
        }
    }

    pub fn saved_run(&self) -> Option<SavedRun> {
        let s = std::fs::read_to_string(self.run_file()).ok()?;
        serde_json::from_str(&s).ok()
    }

    pub fn save_run(&self, r: &SavedRun) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.state_dir)?;
        std::fs::write(self.run_file(), serde_json::to_string_pretty(r)?)?;
        write_dotenv(&self.dotenv_file(), r)?;
        Ok(())
    }
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct SavedRun {
    pub run_id: i64,
    pub report_url: String,
}

/// GitLab `artifacts:reports:dotenv` dosyası: sonraki işler ve environment linki için (SW-5.4).
pub fn write_dotenv(path: &Path, r: &SavedRun) -> anyhow::Result<()> {
    std::fs::write(path, format!("ULAK_RUN_ID={}\nULAK_REPORT_URL={}\n", r.run_id, r.report_url))?;
    Ok(())
}

pub fn os_name() -> String {
    env("ULAK_OS").unwrap_or_else(|| {
        if cfg!(windows) {
            "windows".into()
        } else {
            std::env::consts::OS.into()
        }
    })
}

/// GitLab CI değişkenlerinden koşum bilgisi (SW-4.3, SW-4.6).
pub fn ci_info(project_dir: &Path) -> CiInfo {
    CiInfo {
        project_id: env("CI_PROJECT_ID"),
        project_path: env("CI_PROJECT_PATH").or_else(|| env("ULAK_PROJECT")).unwrap_or_else(|| {
            project_dir
                .file_name()
                .map(|n| format!("yerel/{}", n.to_string_lossy()))
                .unwrap_or_else(|| "yerel/proje".into())
        }),
        project_url: env("CI_PROJECT_URL"),
        branch: env("CI_COMMIT_REF_NAME")
            .or_else(|| env("ULAK_BRANCH"))
            .unwrap_or_else(|| "yerel".into()),
        commit: env("CI_COMMIT_SHA"),
        pipeline_id: env("CI_PIPELINE_ID"),
        pipeline_url: env("CI_PIPELINE_URL"),
        job_id: env("CI_JOB_ID"),
        job_url: env("CI_JOB_URL"),
        os: Some(os_name()),
        app_version: uygulama_surumu(project_dir).0,
        app_name: env("ULAK_UYGULAMA_ADI").or_else(|| env("UYGULAMA_ADI")),
    }
}

/// Test edilen uygulamanın sürümü ve nereden geldiği (SW-4.3). Sıra: `ULAK_UYGULAMA_SURUMU` /
/// `UYGULAMA_SURUMU` (Run pipeline formu, schedule ya da proje CI değişkeni), `ULAK_EXTRA_ARGS`'taki
/// `-D<özellik>=X`, `pom.xml`'deki `<özellik>X</özellik>`. Özellik adı `ULAK_UYGULAMA_OZELLIGI`
/// (varsayılan `uygulama.version`).
pub fn uygulama_surumu(project_dir: &Path) -> (Option<String>, &'static str) {
    if let Some(v) = env("ULAK_UYGULAMA_SURUMU") {
        return (Some(v), "ULAK_UYGULAMA_SURUMU");
    }
    if let Some(v) = env("UYGULAMA_SURUMU") {
        return (Some(v), "UYGULAMA_SURUMU");
    }
    let ozellik = env("ULAK_UYGULAMA_OZELLIGI").unwrap_or_else(|| "uygulama.version".into());
    if let Some(v) = extra_args_surumu(&env("ULAK_EXTRA_ARGS").unwrap_or_default(), &ozellik) {
        return (Some(v), "ULAK_EXTRA_ARGS");
    }
    let pom = std::fs::read_to_string(project_dir.join("pom.xml")).unwrap_or_default();
    match pom_ozelligi(&pom, &ozellik) {
        Some(v) => (Some(v), "pom.xml"),
        None => (None, "yok"),
    }
}

fn extra_args_surumu(args: &str, ozellik: &str) -> Option<String> {
    let on = format!("-D{ozellik}=");
    split_command(args)
        .iter()
        .rev()
        .find_map(|a| a.strip_prefix(&on).map(|v| v.trim().to_string()))
        .filter(|v| !v.is_empty())
}

/// `<ozellik>değer</ozellik>` (ilk geçen; `${…}` gibi çözülmemiş değerler sayılmaz).
fn pom_ozelligi(pom: &str, ozellik: &str) -> Option<String> {
    let ac = format!("<{ozellik}>");
    let i = pom.find(&ac)? + ac.len();
    let j = pom[i..].find('<')?;
    let v = pom[i..i + j].trim();
    (!v.is_empty() && !v.contains("${")).then(|| v.to_string())
}

/// `ulak start` logundaki satır: sürüm divan'a gidiyor mu, nereden.
pub fn uygulama_surumu_satiri(project_dir: &Path) -> String {
    let ad = env("ULAK_UYGULAMA_ADI")
        .or_else(|| env("UYGULAMA_ADI"))
        .map(|a| format!("yazılım: {a} · "))
        .unwrap_or_else(|| "yazılım: (UYGULAMA_ADI boş, proje adı) · ".into());
    ad + &match uygulama_surumu(project_dir) {
        (Some(v), k) => format!("uygulama sürümü: {v} ({k})"),
        (None, _) => "uygulama sürümü: yok (UYGULAMA_SURUMU boş, pom.xml'de <uygulama.version> yok); raporda — görünür".into(),
    }
}

/// Basit komut satırı ayırıcı (kabuk kullanılmaz): boşluk, tek/çift tırnak.
pub fn split_command(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut has = false;
    for ch in s.chars() {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '"') | (None, '\'') => {
                quote = Some(ch);
                has = true;
            }
            (None, c) if c.is_whitespace() => {
                if has || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            (None, c) => cur.push(c),
        }
    }
    if has || !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {

    #[test]
    fn test_sw_4_3_uygulama_surumu_kaynaklari() {
        assert_eq!(
            extra_args_surumu("-Dx=1 -Duygulama.version=1.5.0", "uygulama.version").as_deref(),
            Some("1.5.0")
        );
        assert_eq!(extra_args_surumu("-Duygulama.version=", "uygulama.version"), None);
        let pom = "<project><properties>\n  <uygulama.version> 1.4.0 </uygulama.version>\n</properties></project>";
        assert_eq!(pom_ozelligi(pom, "uygulama.version").as_deref(), Some("1.4.0"));
        assert_eq!(pom_ozelligi("<uygulama.version>${x}</uygulama.version>", "uygulama.version"), None);
        assert_eq!(pom_ozelligi("<project/>", "uygulama.version"), None);
    }

    use super::*;

    #[test]
    fn test_sw_1_1_split_command_without_shell() {
        assert_eq!(split_command("mvn -B test"), vec!["mvn", "-B", "test"]);
        assert_eq!(split_command(r#"a "b c" 'd e' f"#), vec!["a", "b c", "d e", "f"]);
        assert_eq!(split_command(r#"x """#), vec!["x", ""]);
    }
}
