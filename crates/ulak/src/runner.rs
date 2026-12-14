//! `ulak start`: koşumu açar (SW-3.1), izleyiciyi ayrı süreç olarak başlatır (SW-3.2) ve
//! testleri koşar.
//!
//! - Linux: uygulama Xvfb ekranında gerçekten açılır; `xvfb-run -a` her işe boş bir ekran
//!   numarası verir (SW-1.2). Headless/Monocle yok.
//! - Windows: runner oturum açmış kullanıcının masaüstünde çalışmalıdır (SW-1.6); hizmet
//!   oturumu tespit edilirse iş açık mesajla düşer.
//! - Bellek: `MAVEN_OPTS=-Xmx…`, `-Dtest.xmx=…` (surefire argLine), tek fork; OutOfMemoryError
//!   görülürse açık mesajla düşer (SW-1.7).

use crate::ctx::{self, env, env_or, say, Ctx, SavedRun};
use crate::gherkin;
use anyhow::{Context, Result};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const EXIT_OOM: i32 = 3;
pub const EXIT_SESSION: i32 = 4;

pub fn tag_expression(c: &Ctx) -> Result<Option<String>> {
    if let Some(t) = env("ULAK_TAGS") {
        gherkin::TagExpr::parse(&t)?;
        return Ok(Some(t));
    }
    Ok(gherkin::read_features_txt(&c.project_dir.join("features.txt"))?
        .map(|(lines, _)| lines.iter().map(|l| format!("({l})")).collect::<Vec<_>>().join(" or ")))
}

/// SW-3.7: `ULAK_SIRA=on` iken senaryolar tek JVM'de, `ULAK_TAGS`'teki (en dış `or`'lar) ya da
/// `features.txt`'teki satır sırasıyla koşar. Dönen değer sıradaki tag ifadeleri (dışlayıcı değil,
/// yazıldığı gibi); iki parçadan azsa sıranın anlamı yok, `None`.
pub fn sira_ifadeleri(c: &Ctx) -> Result<Option<Vec<String>>> {
    if !matches!(
        env("ULAK_SIRA").as_deref().map(str::to_lowercase).as_deref(),
        Some("on" | "true" | "1")
    ) {
        return Ok(None);
    }
    let ifadeler = match env("ULAK_TAGS") {
        Some(t) => {
            gherkin::TagExpr::parse(&t)?;
            gherkin::ust_duzey_or_parcalari(&t)
        }
        None => gherkin::read_features_txt(&c.project_dir.join("features.txt"))?
            .map(|(lines, _)| lines)
            .unwrap_or_default(),
    };
    Ok((ifadeler.len() > 1).then_some(ifadeler))
}

/// Sıralı koşunun Maven argümanları. Parçalar dosyaya yazılır (Windows'ta `mvn.cmd` üzerinden
/// geçen argümanlarda `|`, `(` gibi karakterlerle uğraşılmasın). Surefire'ın tekrar koşusu kapatılır:
/// kalan bir parça yüzünden bütün sıra baştan koşmasın. `SiraliKosucu`'nun kendi tekrarı varsayılan
/// kapalı (`ULAK_SIRA_TEKRAR`, 0): test projelerinin çoğunun kendi anında-tekrar mekanizması var
/// (`-Dretry.count`); ikisi birden çift tekrar yapardı. `retry.count`'a dokunulmaz.
pub fn sira_argumanlari(c: &Ctx, parcalar: &[String]) -> Result<Vec<String>> {
    std::fs::create_dir_all(&c.state_dir)?;
    let dosya = c.state_dir.join("sira.txt");
    std::fs::write(&dosya, parcalar.join("\n") + "\n")?;
    let dosya = std::fs::canonicalize(&dosya).unwrap_or(dosya);
    Ok(vec![
        format!("-Dulak.sira.dosya={}", dosya.display()),
        format!("-Dulak.sira.tekrar={}", env_or("ULAK_SIRA_TEKRAR", "0")),
        "-Drerun.count=0".into(),
        "-Dsurefire.rerunFailingTestsCount=0".into(),
        format!("-Dtest={}", env_or("ULAK_SIRA_SINIF", "SiraliKosucuTest")),
        "-Dsurefire.failIfNoSpecifiedTests=false".into(),
    ])
}

/// Windows oturum numarasının adı: 0 hizmet oturumudur, diğerleri kullanıcı oturumu.
#[cfg(any(windows, test))]
fn session_label(id: u32) -> String {
    if id == 0 {
        "Services".into()
    } else {
        format!("oturum-{id}")
    }
}

/// Zamanlanmış görevden başlayan süreçlerde SESSIONNAME olmayabilir; oturum Windows'a sorulur.
#[cfg(windows)]
fn windows_session_name() -> Option<String> {
    extern "system" {
        fn GetCurrentProcessId() -> u32;
        fn ProcessIdToSessionId(pid: u32, session: *mut u32) -> i32;
    }
    let mut id = 0u32;
    // SAFETY: id bu çağrı boyunca geçerli, işaretçi yalnızca buraya yazılır
    let ok = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut id) } != 0;
    ok.then(|| session_label(id))
}

#[cfg(not(windows))]
fn windows_session_name() -> Option<String> {
    None
}

/// SW-1.6: Windows'ta runner'ın masaüstü oturumunda olduğunu doğrular.
pub fn windows_session_problem() -> Option<String> {
    if !cfg!(windows) && env("ULAK_FAKE_WINDOWS_SESSION").is_none() {
        return None;
    }
    if env("ULAK_ALLOW_SERVICE_SESSION").as_deref() == Some("true") {
        return None;
    }
    let session = env("SESSIONNAME")
        .or_else(|| env("ULAK_FAKE_WINDOWS_SESSION"))
        .or_else(windows_session_name);
    let user = env("USERNAME").unwrap_or_default();
    if user.ends_with('$') || session.is_none() || session.as_deref() == Some("Services") {
        Some(format!(
            "GitLab runner masaüstü oturumunda değil (kullanıcı: {user}, oturum: {}). TestFX fare/klavye olaylarını \
             gönderemez. Runner'ı Windows hizmeti olarak değil, otomatik oturum açan kullanıcının masaüstünde \
             başlatın (docs/GITLAB_CI_KURULUMU.md, SW-1.6).",
            session.unwrap_or_else(|| "yok".into())
        ))
    } else {
        None
    }
}

pub struct TestCommand {
    pub program: String,
    pub args: Vec<String>,
    pub envs: Vec<(String, String)>,
}

fn locale_is_utf8() -> bool {
    // öncelik: LC_ALL > LC_CTYPE > LANG
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .find_map(|k| env(k).filter(|v| !v.is_empty()))
        .is_some_and(|v| {
            let v = v.to_lowercase();
            v.contains("utf-8") || v.contains("utf8")
        })
}

/// Windows'ta `mvn` bir .cmd dosyasıdır; uzantısız başlatılamaz.
pub fn program_for_os(program: String) -> String {
    if cfg!(windows) && program == "mvn" {
        "mvn.cmd".into()
    } else {
        program
    }
}

pub fn build_test_command(c: &Ctx, tags: Option<&str>) -> TestCommand {
    let mut parts = ctx::split_command(&env_or("ULAK_TEST_COMMAND", "mvn -B test"));
    let first = parts.remove(0);
    let is_maven = first == "mvn" || first.ends_with("mvnw") || first.ends_with("mvnw.cmd");
    let program = program_for_os(first);
    let maven_xmx = env_or("ULAK_MAVEN_XMX", "512m");
    let test_xmx = env_or("ULAK_TEST_XMX", "768m");
    if is_maven || env("ULAK_FORCE_MAVEN_ARGS").is_some() {
        parts.push(format!("-Dtest.xmx={test_xmx}"));
        parts.push(format!("-Dallure.results.directory={}", c.results_dir.display()));
        // canlı olay eklentisi (CanliOlayEklentisi) bu dosyaya yazar, ulak watch okur
        parts.push(format!("-Dulak.canli.dosya={}", c.live_events_file().display()));
        if let Some(t) = tags {
            parts.push(format!("-Dcucumber.filter.tags={t}"));
        }
    }
    if let Some(extra) = env("ULAK_EXTRA_ARGS") {
        parts.extend(ctx::split_command(&extra));
    }
    let mut maven_opts = env("MAVEN_OPTS").unwrap_or_default();
    if !maven_opts.contains("-Xmx") {
        maven_opts = format!("{maven_opts} -Xmx{maven_xmx} -XX:+ExitOnOutOfMemoryError")
            .trim()
            .to_string();
    }
    if !maven_opts.contains("stdout.encoding") {
        maven_opts.push_str(" -Dstdout.encoding=UTF-8 -Dstderr.encoding=UTF-8");
    }
    let mut envs = vec![
        ("MAVEN_OPTS".to_string(), maven_opts),
        ("ULAK_VIDEO_FPS".to_string(), env_or("ULAK_VIDEO_FPS", "5")),
    ];
    // Runner sistem servisi olarak çoğu zaman POSIX (ASCII) dil ayarıyla çalışır; Java o zaman
    // komut satırındaki Türkçe karakterleri bozar (tag ve senaryo adı filtreleri eşleşmez).
    if !cfg!(windows) && !locale_is_utf8() {
        envs.push(("LC_ALL".to_string(), "C.UTF-8".to_string()));
    }
    wrap_display(TestCommand {
        program,
        args: parts,
        envs,
    })
}

/// SW-1.2: Linux'ta komutu Xvfb ekranında çalıştırır (`xvfb-run -a -n`: her işe boş ekran numarası).
pub fn wrap_display(mut cmd: TestCommand) -> TestCommand {
    let xvfb = env_or("ULAK_XVFB", "auto");
    let use_xvfb = cfg!(target_os = "linux") && (xvfb == "on" || (xvfb == "auto" && env("DISPLAY").is_none()));
    if !use_xvfb {
        return cmd;
    }
    let screen = env_or("ULAK_SCREEN", "1920x1080");
    // `xvfb-run -a` boş ekranı 99'dan başlayarak arar; aynı anda başlayan iki iş ikisi de :99'u
    // boş görüp çakışabiliyor. Aramayı süreç numarasına göre farklı yerden başlatınca çakışmaz.
    let start = 99 + std::process::id() % 400;
    let mut args = vec![
        "-a".to_string(),
        "-n".to_string(),
        start.to_string(),
        "-s".to_string(),
        format!("-screen 0 {screen}x24 -nolisten tcp"),
        cmd.program,
    ];
    args.append(&mut cmd.args);
    cmd.envs.push(("GDK_BACKEND".into(), "x11".into()));
    TestCommand {
        program: env_or("ULAK_XVFB_RUN", "xvfb-run"),
        args,
        envs: cmd.envs,
    }
}

fn is_oom_line(l: &str) -> bool {
    l.contains("java.lang.OutOfMemoryError")
        || l.contains("Terminating due to java.lang.OutOfMemoryError")
        || l.contains("Cannot allocate memory")
}

/// Komutu koşar; çıktıyı satır satır basar, bellek hatasını yakalar. (çıkış kodu, oom)
pub fn run_streaming(cmd: &TestCommand, cwd: &std::path::Path) -> Result<(i32, bool)> {
    let mut command = Command::new(&cmd.program);
    command
        .args(&cmd.args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in &cmd.envs {
        command.env(k, v);
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("test komutu başlatılamadı: {}", cmd.program))?;
    crate::iptal::kaydet(child.id());
    let oom = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::new();
    for stream in [
        child.stdout.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
        child.stderr.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
    ]
    .into_iter()
    .flatten()
    {
        let oom = oom.clone();
        handles.push(std::thread::spawn(move || {
            for line in BufReader::new(stream).split(b'\n').map_while(Result::ok) {
                let l = String::from_utf8_lossy(&line);
                if is_oom_line(&l) {
                    oom.store(true, Ordering::Relaxed);
                }
                println!("{}", l.trim_end_matches('\r'));
            }
        }));
    }
    let status = child.wait()?;
    crate::iptal::birak(child.id());
    for h in handles {
        let _ = h.join();
    }
    Ok((status.code().unwrap_or(1), oom.load(Ordering::Relaxed)))
}

fn spawn_watcher(c: &Ctx, run_id: i64) -> Option<std::process::Child> {
    if env("ULAK_WATCH").as_deref() == Some("off") {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let log = std::fs::File::create(c.state_dir.join("watch.log")).ok()?;
    let log2 = log.try_clone().ok()?;
    match Command::new(exe)
        .arg("watch")
        .arg("--run-id")
        .arg(run_id.to_string())
        .current_dir(&c.project_dir)
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(log2)
        .spawn()
    {
        Ok(ch) => {
            crate::iptal::kaydet(ch.id());
            Some(ch)
        }
        Err(e) => {
            say(format!("izleyici başlatılamadı ({e}); sonuçlar iş sonunda toplu gönderilecek"));
            None
        }
    }
}

pub fn start(c: &Ctx, run_tests: bool) -> Result<i32> {
    if let Some(p) = windows_session_problem() {
        say(format!("HATA: {p}"));
        return Ok(EXIT_SESSION);
    }
    std::fs::create_dir_all(&c.state_dir)?;
    let _ = std::fs::remove_file(c.stop_file());
    let _ = std::fs::remove_file(c.kapandi_file());
    let _ = std::fs::remove_file(c.state_dir.join("sent.txt"));
    // önceki koşumun sonuçları karışmasın
    if run_tests && c.results_dir.exists() && env("ULAK_KEEP_RESULTS").is_none() {
        let _ = std::fs::remove_dir_all(&c.results_dir);
        let _ = std::fs::remove_file(c.live_events_file());
    }
    // SW-7.2: auto-fix pipeline'ında tek senaryo (ulak fix push'ta `ULAK_SENARYO` verir);
    // ULAK_TAGS ve features.txt'nin önüne geçer
    let senaryo = env("ULAK_SENARYO");
    let tags = if senaryo.is_some() { None } else { tag_expression(c)? };
    let sira = if senaryo.is_some() { None } else { sira_ifadeleri(c)? };
    let expr = tags.as_deref().map(gherkin::TagExpr::parse).transpose()?;
    let mut planned = gherkin::plan(&c.project_dir, expr.as_ref())?;
    if let Some(ad) = &senaryo {
        planned.retain(|p| &p.name == ad);
        say(format!("yalnızca bu senaryo koşacak (ULAK_SENARYO): {ad}"));
    }
    let sira_parcalari = sira.as_ref().map(|s| gherkin::sirali_parcalar(s));
    if let (Some(ifadeler), Some(parcalar)) = (&sira, &sira_parcalari) {
        // beklenen liste koşu sırasında: canlı ekranda sıradaki senaryolar doğru sırada görünür
        let exprs: Vec<_> = parcalar.iter().map(|p| gherkin::TagExpr::parse(p)).collect::<Result<_>>()?;
        planned.sort_by_key(|p| exprs.iter().position(|e| e.eval(&p.tags)).unwrap_or(usize::MAX));
        let liste = ifadeler
            .iter()
            .enumerate()
            .map(|(i, t)| format!("{}) {t}", i + 1))
            .collect::<Vec<_>>();
        say(format!("sıralı koşu (tek JVM, ULAK_SIRA): {}", liste.join("  ")));
    }
    let ci = ctx::ci_info(&c.project_dir);
    say(ctx::uygulama_surumu_satiri(&c.project_dir));
    let mut body = serde_json::to_value(&ci)?;
    body["total"] = (planned.len() as i64).into();
    body["expected"] = planned
        .iter()
        .map(|p| serde_json::json!({ "name": p.name, "feature": p.feature }))
        .collect::<Vec<_>>()
        .into();
    let client = c.client();
    let reply = client.with_retry("koşum açma", || client.post_json("/api/ci/runs/start", &body));
    let saved = match reply.and_then(|r| crate::client::ensure_ok(r, "koşum açma")) {
        Ok(r) => {
            let v = r.json()?;
            let saved = SavedRun {
                run_id: v["run_id"].as_i64().unwrap_or(0),
                report_url: v["report_url"].as_str().unwrap_or("").to_string(),
            };
            c.save_run(&saved)?;
            ctx::set_run_id(saved.run_id);
            crate::iptal::kosum(&c.server, &c.token, saved.run_id);
            say(format!(
                "koşum açıldı: {} senaryo bekleniyor. Canlı durum: {}/live",
                planned.len(),
                saved.report_url
            ));
            Some(saved)
        }
        Err(e) => {
            if e.to_string().contains("uyumsuz") {
                say(format!("HATA: {e}"));
                return Ok(2);
            }
            say(format!(
                "UYARI: sunucuya ulaşılamadı ({e}); testler yine koşacak, sonuçlar sonra gönderilecek (SW-2.6)"
            ));
            None
        }
    };
    if !run_tests {
        return Ok(0);
    }
    let mut watcher = saved.as_ref().and_then(|s| spawn_watcher(c, s.run_id));
    let mut cmd = match &sira_parcalari {
        Some(parcalar) => {
            let mut cmd = build_test_command(c, None);
            cmd.args.extend(sira_argumanlari(c, parcalar)?);
            cmd
        }
        None => build_test_command(c, tags.as_deref()),
    };
    if let Some(ad) = &senaryo {
        cmd.args.push(crate::filtre::Filtre::Ad(ad.clone()).arguman());
    }
    say(format!("testler başlıyor: {} {}", cmd.program, cmd.args.join(" ")));
    let started = Instant::now();
    let result = run_streaming(&cmd, &c.project_dir);
    crate::iptal::surerken_bekle();
    // izleyiciye bitişi bildir, son dosyaları göndermesi için bekle
    let _ = std::fs::write(c.stop_file(), "bitti");
    // izleyici her şeyi gönderdiyse true
    let mut izleyici_tamam = false;
    if let Some(w) = watcher.as_mut() {
        let deadline = Instant::now() + Duration::from_secs(env("ULAK_WATCH_DRAIN_SECS").and_then(|v| v.parse().ok()).unwrap_or(30));
        loop {
            match w.try_wait() {
                Ok(Some(st)) => {
                    izleyici_tamam = st.success();
                    break;
                }
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(200)),
                _ => {
                    let _ = w.kill();
                    break;
                }
            }
        }
        crate::iptal::birak(w.id());
    }
    // SW-3.5: koşum test işinde bitirilir. Test düşse ve GitLab artifact'ı yüklenemese de sonuçlar
    // divan'da olur; report işi yalnızca yedektir.
    if saved.is_some() {
        if !izleyici_tamam {
            say("izleyicinin gönderemediği sonuçlar toplu gönderiliyor");
            let _ = crate::upload::upload(c);
        }
        if crate::upload::finish(c, "finished").unwrap_or(1) == 0 {
            let _ = std::fs::write(c.kapandi_file(), "test işinde bitirildi");
        }
    }
    let (code, oom) = result?;
    say(format!("testler bitti: çıkış kodu {code}, süre {} sn", started.elapsed().as_secs()));
    if oom {
        say(format!(
            "HATA: BELLEK SINIRI AŞILDI (java.lang.OutOfMemoryError). Test JVM sınırı ULAK_TEST_XMX={}, Maven sınırı ULAK_MAVEN_XMX={}. \
             Gerekirse CI değişkeniyle artırın (SW-1.7).",
            env_or("ULAK_TEST_XMX", "768m"),
            env_or("ULAK_MAVEN_XMX", "512m")
        ));
        return Ok(EXIT_OOM);
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sw_1_6_session_zero_is_service_session() {
        assert_eq!(session_label(0), "Services");
        assert_eq!(session_label(16), "oturum-16");
    }

    #[test]
    fn test_sw_1_7_memory_limits_in_test_command() {
        let c = Ctx {
            server: String::new(),
            token: String::new(),
            project_dir: ".".into(),
            state_dir: ".ulak".into(),
            results_dir: "r".into(),
        };
        let cmd = build_test_command(&c, Some("@smoke"));
        let all = format!("{} {}", cmd.program, cmd.args.join(" "));
        assert!(all.contains("-Dtest.xmx="));
        assert!(all.contains("-Dcucumber.filter.tags=@smoke"));
        let mo = &cmd.envs.iter().find(|(k, _)| k == "MAVEN_OPTS").unwrap().1;
        assert!(mo.contains("-Xmx"));
    }

    #[test]
    fn test_sw_1_7_oom_detected() {
        assert!(is_oom_line(
            "Exception in thread \"main\" java.lang.OutOfMemoryError: Java heap space"
        ));
        assert!(!is_oom_line("Tests run: 3"));
    }
}
