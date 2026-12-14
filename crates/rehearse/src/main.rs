//! Prova (SW-10.2): CI akışını yerelde benzetir. Her yeni CI adımı buraya eklenir.
//!
//!   cargo run -p rehearse
//!
//! Sunucu gerçek bir süreç olarak açılır; ulak gerçek ikilidir. Testler yerine `fake-tests`
//! alt komutu Allure örneklerini (testdata) senaryo senaryo yazar.

use anyhow::Result;
use common::allure::{file_kind, parse_container, parse_result, FileKind};
use rehearse::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()
}

/// Sahte test koşusu: ulak'ın Maven'a verdiği argümanları alır, sonuçları sırayla yazar.
fn fake_tests(args: &[String]) -> i32 {
    let mut sample = sample_dir();
    let mut delay = 200u64;
    let mut env_out: Option<PathBuf> = None;
    let mut results: Option<PathBuf> = None;
    let mut oom = false;
    let mut events_file: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--sample" => {
                sample = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--delay-ms" => {
                delay = args[i + 1].parse().unwrap();
                i += 1;
            }
            "--env-out" => {
                env_out = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--oom" => oom = true,
            a if a.starts_with("-Dallure.results.directory=") => results = Some(PathBuf::from(&a["-Dallure.results.directory=".len()..])),
            a if a.starts_with("-Dulak.canli.dosya=") => events_file = Some(PathBuf::from(&a["-Dulak.canli.dosya=".len()..])),
            _ => {}
        }
        i += 1;
    }
    if let Some(p) = &env_out {
        let info = serde_json::json!({
            "args": args,
            "maven_opts": std::env::var("MAVEN_OPTS").unwrap_or_default(),
            "display": std::env::var("DISPLAY").unwrap_or_default(),
        });
        std::fs::write(p, info.to_string()).unwrap();
    }
    if oom {
        println!("[INFO] Running RunCucumberTest");
        eprintln!("Exception in thread \"main\" java.lang.OutOfMemoryError: Java heap space");
        return 1;
    }
    let results = results.expect("-Dallure.results.directory yok");
    std::fs::create_dir_all(&results).unwrap();
    // sonuçları başlama zamanına göre sırala, her sonuçtan önce ekleri ve container'ı yaz
    let mut res = Vec::new();
    let mut containers: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let mut container_atts: HashMap<PathBuf, Vec<String>> = HashMap::new();
    for e in std::fs::read_dir(&sample).unwrap().flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        match file_kind(&n) {
            FileKind::Result => res.push(parse_result(&std::fs::read(e.path()).unwrap()).unwrap()),
            FileKind::Container => {
                let c = parse_container(&std::fs::read(e.path()).unwrap()).unwrap();
                for ch in &c.children {
                    containers.entry(ch.clone()).or_default().push(e.path());
                }
                container_atts.insert(
                    e.path(),
                    c.afters
                        .iter()
                        .chain(c.befores.iter())
                        .flat_map(|f| f.attachments.iter().map(|a| a.source.clone()))
                        .collect(),
                );
            }
            _ => {}
        }
    }
    res.sort_by_key(|r| r.start.unwrap_or(0));
    let mut failed = false;
    let log = env_out.as_ref().map(|p| p.with_extension("written"));
    // CanliOlayEklentisi ile aynı biçimde olay yazar
    let emit = |v: serde_json::Value| {
        if let Some(p) = &events_file {
            use std::io::Write;
            if let Some(d) = p.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(p).unwrap();
            writeln!(f, "{v}").unwrap();
        }
    };
    for (idx, r) in res.iter().enumerate() {
        let feature = r.feature().unwrap_or("").to_string();
        let line: i64 = r
            .full_name
            .as_deref()
            .and_then(|f| f.rsplit(':').next())
            .and_then(|x| x.parse().ok())
            .unwrap_or(0);
        emit(
            serde_json::json!({ "tur": "senaryo_basladi", "zaman": now_ms(), "ad": r.name, "feature": feature, "uri": "classpath:features/giris.feature", "satir": line }),
        );
        if let Some(st) = r.steps.first() {
            emit(serde_json::json!({ "tur": "adim_basladi", "zaman": now_ms(), "metin": st.name, "sira": 1 }));
        }
        std::thread::sleep(Duration::from_millis(delay));
        for (k, st) in r.steps.iter().enumerate() {
            let d = match st.status.unwrap_or_default() {
                common::allure::Status::Passed => "PASSED",
                common::allure::Status::Skipped => "SKIPPED",
                common::allure::Status::Unknown => "UNDEFINED",
                _ => "FAILED",
            };
            emit(
                serde_json::json!({ "tur": "adim_bitti", "zaman": now_ms(), "metin": st.name, "sira": k + 1, "durum": d, "sure_ms": 10, "hata": null }),
            );
        }
        let mut files: Vec<String> = r.all_attachments().iter().map(|a| a.source.clone()).collect();
        for cp in containers.get(&r.uuid).cloned().unwrap_or_default() {
            files.extend(container_atts.get(&cp).cloned().unwrap_or_default());
            files.push(cp.file_name().unwrap().to_string_lossy().to_string());
        }
        files.push(format!("{}-result.json", r.uuid));
        for f in files {
            let src = sample.join(&f);
            if src.exists() {
                std::fs::copy(&src, results.join(&f)).unwrap();
            }
        }
        if let Some(l) = &log {
            use std::io::Write;
            let mut fh = std::fs::OpenOptions::new().create(true).append(true).open(l).unwrap();
            writeln!(fh, "{} {}", idx + 1, now_ms()).unwrap();
        }
        failed |= r.status().is_failure();
        let d = match r.status() {
            common::allure::Status::Passed => "PASSED",
            common::allure::Status::Unknown => "UNDEFINED",
            _ => "FAILED",
        };
        emit(serde_json::json!({ "tur": "senaryo_bitti", "zaman": now_ms(), "ad": r.name, "durum": d, "sure_ms": delay }));
        println!("[fake-tests] {} → {}", r.name, r.status().as_str());
    }
    if failed {
        1
    } else {
        0
    }
}

fn project_copy(root: &Path, name: &str) -> Result<PathBuf> {
    let p = root.join(name);
    copy_dir(&workspace_root().join("ornek-test-projesi"), &p)?;
    Ok(p)
}

fn total_attempts(run: &serde_json::Value) -> i64 {
    run["senaryolar"]
        .as_array()
        .map(|a| a.iter().map(|s| s["deneme_sayisi"].as_i64().unwrap_or(0)).sum())
        .unwrap_or(0)
}

fn fake_cmd(sample: &Path, delay: u64, env_out: &Path, extra: &str) -> String {
    format!(
        "\"{}\" fake-tests --sample \"{}\" --delay-ms {delay} --env-out \"{}\" {extra}",
        exe("rehearse").display(),
        sample.display(),
        env_out.display()
    )
}

fn template_checks(ck: &mut Checks) -> Result<()> {
    let text = std::fs::read_to_string(workspace_root().join("ci/gitlab/template/.gitlab-ci.yml"))?;
    let y: serde_yaml::Value = serde_yaml::from_str(&text)?;
    let stages: Vec<String> = y["stages"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect();
    ck.check(
        "SW-1.1",
        "şablonda test → report → fix aşamaları",
        stages == ["test", "report", "fix"],
        format!("{stages:?}"),
    );
    // auto-fix push'u test + report'u koşar (yalnızca düzeltilen senaryo), fix döngüsü başlatmaz; MR pipeline'ında tekrar koşulmaz
    let first_rule_ifs = |job: &str| -> Vec<String> {
        y[job]["rules"]
            .as_sequence()
            .map(|r| r.iter().filter_map(|x| x["if"].as_str().map(String::from)).collect())
            .unwrap_or_default()
    };
    for os in ["linux", "windows"] {
        let fix = first_rule_ifs(&format!("ulak-fix-{os}"));
        let test = first_rule_ifs(&format!("ulak-test-{os}"));
        ck.check(
            "SW-7.2",
            &format!("{os}: auto-fix branch'inde fix işi yok, test ve report kendiliğinden koşar (ULAK_FIX_PIPELINE=senaryo); MR pipeline'ında yok"),
            fix.iter().any(|r| r.contains("auto-fix") && !r.contains("ULAK_FIX_PIPELINE"))
                && !test.iter().any(|r| r.contains("auto-fix"))
                && !first_rule_ifs(&format!("ulak-report-{os}")).iter().any(|r| r.contains("auto-fix"))
                && y["variables"]["ULAK_FIX_PIPELINE"].as_str() == Some("senaryo")
                && fix.iter().chain(&test).filter(|r| r.contains("merge_request_event")).count() == 2,
            format!("{fix:?} {test:?}"),
        );
    }
    ck.check(
        "SW-4.5",
        "şablonda LLM değerlendirmesi düzeltmeden önce koşar",
        y[".ulak-fix"]["script"]
            .as_sequence()
            .is_some_and(|s| s.len() == 2 && s[0].as_str() == Some("ulak degerlendir") && s[1].as_str() == Some("ulak fix")),
        "",
    );
    for os in ["linux", "windows"] {
        let tag_ok = ["test", "report", "fix"].iter().all(|k| {
            let job = &y[format!("ulak-{k}-{os}").as_str()];
            job.is_mapping()
        });
        ck.check("SW-1.1", &format!("{os} için 3 iş tanımlı"), tag_ok, "");
        let base = &y[format!(".ulak-{os}").as_str()];
        ck.check(
            "SW-1.1",
            &format!("{os} işleri '{os}' etiketli runner'a gider"),
            base["tags"][0].as_str() == Some(os),
            "",
        );
        for k in ["report", "fix"] {
            let rules = y[format!("ulak-{k}-{os}").as_str()]["rules"].as_sequence().unwrap();
            let last = rules.last().unwrap();
            ck.check(
                "SW-1.1",
                &format!("{k}-{os} test işi düşse de çalışır (when: always)"),
                last["when"].as_str() == Some("always"),
                "",
            );
        }
    }
    let mut only_ulak = true;
    for k in [".ulak-test", ".ulak-report", ".ulak-fix"] {
        for line in y[k]["script"].as_sequence().unwrap() {
            only_ulak &= line.as_str().unwrap_or("").starts_with("ulak ");
        }
    }
    ck.check("SW-1.1", "script satırları yalnızca ulak alt komutlarını çağırır", only_ulak, "");
    let vars = &y["variables"];
    ck.check(
        "SW-1.7",
        "bellek sınırları CI değişkeni (ULAK_MAVEN_XMX, ULAK_TEST_XMX)",
        vars["ULAK_MAVEN_XMX"].is_string() && vars["ULAK_TEST_XMX"].is_string(),
        "",
    );
    ck.check(
        "SW-1.2",
        "Linux'ta Xvfb sabit çözünürlük (ULAK_XVFB, ULAK_SCREEN)",
        vars["ULAK_XVFB"].as_str() == Some("on") && vars["ULAK_SCREEN"].is_string(),
        "",
    );
    ck.check(
        "SW-5.4",
        "rapor linki pipeline environment linkinde",
        y[".ulak-report"]["environment"]["url"].as_str() == Some("$ULAK_REPORT_URL"),
        "",
    );
    ck.check(
        "SW-2.6",
        "gönderilemeyen sonuçlar artifact olarak saklanır",
        y[".ulak-report"]["artifacts"]["paths"]
            .as_sequence()
            .is_some_and(|p| p.iter().any(|x| x.as_str() == Some(".ulak/queue/"))),
        "",
    );
    ck.check(
        "SW-2.6",
        "GitLab bağlantısı koparsa kod ve artifact alma yeniden denenir",
        y["variables"]["GET_SOURCES_ATTEMPTS"].is_string() && y["variables"]["ARTIFACT_DOWNLOAD_ATTEMPTS"].is_string(),
        "",
    );
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("fake-tests") => std::process::exit(fake_tests(&args[1..])),
        Some("fake-opencode") => std::process::exit(fake_opencode()),
        Some("fake-degerlendir") => std::process::exit(fake_degerlendir()),
        Some("fake-asili-torun") => {
            // ajan öldürülünce torun da ölmeli: yaşarsa bu dosyayı yazar
            std::thread::sleep(std::time::Duration::from_secs(4));
            if let Ok(p) = std::env::var("ULAK_FAKE_TORUN_DOSYASI") {
                let _ = std::fs::write(p, "torun yaşıyor");
            }
            std::thread::sleep(std::time::Duration::from_secs(26));
            std::process::exit(0)
        }
        Some("fake-validate") => std::process::exit(
            std::env::var("ULAK_FAKE_VALIDATE")
                .map(|v| if v == "fail" { 1 } else { 0 })
                .unwrap_or(0),
        ),
        _ => {}
    }
    println!("== divan prova (SW-10.2) ==");
    build_binaries()?;
    let mut ck = Checks::default();
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();

    println!("\n-- CI şablonu");
    template_checks(&mut ck)?;

    println!("\n-- Sunucu ve ulak dağıtımı");
    let mut server = Server::new(&root.join("data"));
    std::fs::create_dir_all(server.data_dir.join("tools"))?;
    let tools_name = if cfg!(windows) { "ulak-windows.exe" } else { "ulak-linux" };
    std::fs::copy(exe("ulak"), server.data_dir.join("tools").join(tools_name))?;
    server.start()?;
    let os = if cfg!(windows) { "windows" } else { "linux" };
    let (st, bin) = get_bytes(&format!("{}/api/tools/ulak?os={os}", server.url()))?;
    let proj = project_copy(root, "proje")?;
    let ulak_path = proj.join(format!("ulak{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&ulak_path, &bin)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ulak_path, std::fs::Permissions::from_mode(0o755))?;
    }
    let mut s = Ulak::new(&ulak_path, &proj, &server.url());
    let ver = s.run(&["--version"])?;
    ck.check(
        "SW-10.9",
        "ulak sunucudan indirilir ve çalışır",
        st == 200 && ver.code == 0,
        format!("{st} {}", ver.text),
    );
    // 0.2.0 sözleşmesi değişti: 0.1.x ulak reddedilir (iş 2 koduyla düşer, yeni ulak indirilir)
    let auth = format!("Bearer {TOKEN}");
    let (eski, _, govde) = get_with(
        &format!("{}/api/ci/ping", server.url()),
        &[("authorization", auth.as_str()), ("x-ulak-version", "0.1.5")],
    )?;
    let govde = String::from_utf8_lossy(&govde).to_string();
    ck.check(
        "SW-10.9",
        "eski MINOR (0.1.x) ulak sunucuda reddedilir, mesaj yeni ulak'ın adresini verir",
        eski == 409 && govde.contains("/api/tools/ulak"),
        format!("{eski} {govde}"),
    );

    println!("\n-- Ön kontrol");
    let pf = s.run(&["preflight"])?;
    ck.check("SW-1.5", "örnek proje ön kontrolü geçer", pf.code == 0, &pf.text);
    let bad = project_copy(root, "eksik")?;
    let pom = std::fs::read_to_string(bad.join("pom.xml"))?.replace("allure-cucumber7-jvm", "yok");
    std::fs::write(bad.join("pom.xml"), pom)?;
    let sb = Ulak::new(&ulak_path, &bad, &server.url());
    let pf = sb.run(&["preflight"])?;
    ck.check(
        "SW-1.5",
        "adaptör eksikse açık mesajla düşer",
        pf.code == 1 && pf.text.contains("Allure adaptörü eksik"),
        &pf.text,
    );

    println!("\n-- Test işi: start + watch (canlı)");
    let env_out = root.join("env-1.json");
    s.set("ULAK_TEST_COMMAND", fake_cmd(&sample_dir(), 700, &env_out, ""))
        .set("ULAK_FORCE_MAVEN_ARGS", "1")
        .set("ULAK_WATCH_INTERVAL_MS", "300");
    let has_xvfb = cfg!(target_os = "linux") && Path::new("/usr/bin/xvfb-run").exists();
    s.set("ULAK_XVFB", if has_xvfb { "on" } else { "off" });
    // ikinci proje aynı anda koşar (SW-1.2: ekranlar karışmaz)
    let proj2 = project_copy(root, "proje2")?;
    let env_out2 = root.join("env-2.json");
    let mut s2 = Ulak::new(&ulak_path, &proj2, &server.url());
    s2.set("ULAK_TEST_COMMAND", fake_cmd(&sample_dir(), 100, &env_out2, ""))
        .set("ULAK_FORCE_MAVEN_ARGS", "1")
        .set("CI_PROJECT_ID", "4343")
        .set("CI_PROJECT_PATH", "prova/ikinci")
        .set("ULAK_XVFB", if has_xvfb { "on" } else { "off" });
    let mut child2 = s2.command(&["start"]).stdout(std::process::Stdio::null()).spawn()?;
    let mut child = s.command(&["start"]).stdout(std::process::Stdio::piped()).spawn()?;
    // koşum id'si
    let t0 = Instant::now();
    let mut run_id = 0;
    while t0.elapsed() < Duration::from_secs(15) {
        if let Ok(t) = std::fs::read_to_string(proj.join(".ulak/run.json")) {
            run_id = serde_json::from_str::<serde_json::Value>(&t)?["run_id"].as_i64().unwrap_or(0);
            if run_id > 0 {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut progress_seen = String::new();
    let mut current_seen = String::new();
    let mut visible_at: HashMap<i64, u128> = HashMap::new();
    while child.try_wait()?.is_none() {
        if let Ok(live) = get_json(&format!("{}/api/runs/{run_id}/live", server.url())) {
            if live["current"]["active"] == true && live["current"]["step"].is_string() && current_seen.is_empty() {
                current_seen = format!("{} → {}", live["current"]["name"], live["current"]["step"]);
            }
        }
        if let Ok(run) = get_json(&format!("{}/api/runs/{run_id}", server.url())) {
            let n = total_attempts(&run);
            for k in 1..=n {
                visible_at.entry(k).or_insert_with(now_ms);
            }
            if run["kosum"]["status"] == "running" && run["kosum"]["total"].as_i64().unwrap_or(0) > 0 {
                progress_seen = format!("{}/{}", run["kosum"]["total"], run["kosum"]["total_expected"]);
            }
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    let code = child.wait()?.code().unwrap_or(-1);
    let _ = child2.wait();
    let mut out = String::new();
    std::io::Read::read_to_string(child.stdout.as_mut().unwrap(), &mut out)?;
    ck.check(
        "SW-3.1",
        "koşum testler bitmeden ilerlemeyle görünür (x/7)",
        progress_seen.ends_with("/7"),
        format!("görülen: {progress_seen:?}"),
    );
    ck.check("SW-1.1", "test işi kalan senaryoda düşer (çıkış 1)", code == 1, &out);
    ck.check(
        "SW-3.4",
        "şu an koşan senaryo ve adımı canlı görünür (Cucumber olayları)",
        !current_seen.is_empty(),
        "olay görülmedi",
    );
    if !current_seen.is_empty() {
        println!("           görülen: {current_seen}");
    }
    let written = std::fs::read_to_string(env_out.with_extension("written")).unwrap_or_default();
    let mut worst = 0u128;
    let mut missing = 0;
    for line in written.lines() {
        let mut it = line.split_whitespace();
        let (k, t): (i64, u128) = (it.next().unwrap().parse()?, it.next().unwrap().parse()?);
        match visible_at.get(&k) {
            Some(v) => worst = worst.max(v.saturating_sub(t)),
            None => missing += 1,
        }
    }
    // son sonuçlar test bittikten sonra görünebilir; onları sayma
    ck.check(
        "SW-3.2",
        "senaryo bittikten en geç 5 sn sonra görünür",
        worst <= 5000 && missing <= 2,
        format!("en kötü {worst} ms, görülmeyen {missing}"),
    );
    let info: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&env_out)?)?;
    let args_s = info["args"].to_string();
    ck.check(
        "SW-1.7",
        "Maven ve test JVM'ine bellek sınırı verilir",
        info["maven_opts"].as_str().unwrap_or("").contains("-Xmx512m") && args_s.contains("-Dtest.xmx=768m"),
        info.to_string(),
    );
    ck.check(
        "SW-1.5",
        "features.txt tag'leri testlere geçer",
        args_s.contains("-Dcucumber.filter.tags=(@giris)"),
        &args_s,
    );
    if has_xvfb {
        let info2: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&env_out2).unwrap_or("{}".into()))?;
        let (d1, d2) = (info["display"].as_str().unwrap_or(""), info2["display"].as_str().unwrap_or(""));
        ck.check(
            "SW-1.2",
            "testler Xvfb ekranında koşar; aynı anda iki iş farklı ekran alır",
            !d1.is_empty() && !d2.is_empty() && d1 != d2,
            format!("{d1} / {d2}"),
        );
    } else {
        println!("  [ATLANDI] SW-1.2  xvfb-run yok");
    }

    let env_file = std::fs::read_to_string(proj.join("ulak.env")).unwrap_or_default();
    ck.check(
        "SW-5.4",
        "rapor linki test işinin çıktısında ve ulak.env'de",
        out.contains(&format!("Rapor: {}/runs/{run_id}", server.url())) && env_file.contains("ULAK_REPORT_URL="),
        &out,
    );
    let kosum = get_json(&format!("{}/api/runs/{run_id}", server.url()))?;
    ck.check(
        "SW-3.5",
        "koşum test işinde bitirilir (test düşse de; report işine ve artifact'a bağlı değil)",
        kosum["kosum"]["status"] == "finished" && out.contains("koşum finished"),
        kosum["kosum"]["status"].to_string(),
    );

    println!("\n-- Report işi: upload + finish (yedek)");
    let up = s.run(&["upload"])?;
    ck.check(
        "SW-3.5",
        "report işi: test işinde bitirilen koşum tekrar gönderilmez",
        up.code == 0 && up.text.contains("yapılacak bir şey yok"),
        &up.text,
    );
    ck.check(
        "SW-10.7",
        "ulak çıktısında her satırda run_id",
        up.text
            .lines()
            .filter(|l| l.starts_with("[ulak"))
            .all(|l| l.contains(&format!("run_id={run_id}"))),
        &up.text,
    );
    let fin = s.run(&["finish"])?;
    let run = get_json(&format!("{}/api/runs/{run_id}", server.url()))?;
    ck.check(
        "SW-3.5",
        "finish koşumu bitirir",
        fin.code == 0 && run["kosum"]["status"] == "finished",
        &fin.text,
    );
    ck.check(
        "SW-3.3",
        "artımlı + toplu sonuç tutarlı: 7 senaryo, 11 deneme, tekrar yok",
        run["kosum"]["total"] == 7 && total_attempts(&run) == 11 && run["kosum"]["passed"] == 4,
        run["kosum"].to_string(),
    );
    ck.check(
        "SW-4.3",
        "CI bilgisi kaydedildi",
        run["kosum"]["pipeline_id"] == "777" && run["kosum"]["commit_sha"].as_str().is_some_and(|c| c.starts_with("0123")),
        run["kosum"].to_string(),
    );

    println!("\n-- Bellek sınırı aşımı");
    let mut s3 = Ulak::new(&ulak_path, &proj, &server.url());
    s3.set("ULAK_TEST_COMMAND", fake_cmd(&sample_dir(), 0, &root.join("env-oom.json"), "--oom"))
        .set("ULAK_FORCE_MAVEN_ARGS", "1")
        .set("ULAK_XVFB", "off");
    let o = s3.run(&["start"])?;
    ck.check(
        "SW-1.7",
        "OutOfMemoryError → iş açık mesajla düşer",
        o.code == 3 && o.text.contains("BELLEK SINIRI AŞILDI"),
        &o.text,
    );

    println!("\n-- Windows oturum kontrolü");
    if !cfg!(windows) {
        let mut s4 = Ulak::new(&ulak_path, &proj, &server.url());
        s4.set("ULAK_FAKE_WINDOWS_SESSION", "Services");
        let o = s4.run(&["start", "--no-tests"])?;
        ck.check(
            "SW-1.6",
            "runner hizmet oturumundaysa açık mesajla düşer (benzetim)",
            o.code == 4 && o.text.contains("masaüstü oturumunda değil"),
            &o.text,
        );
    }

    println!("\n-- Sunucu koşum sırasında kapanıp açılır (SW-2.6)");
    let proj3 = project_copy(root, "proje3")?;
    let mut s5 = Ulak::new(&ulak_path, &proj3, &server.url());
    s5.set("ULAK_TEST_COMMAND", fake_cmd(&sample_dir(), 500, &root.join("env-3.json"), ""))
        .set("ULAK_FORCE_MAVEN_ARGS", "1")
        .set("ULAK_XVFB", "off")
        .set("ULAK_WATCH_INTERVAL_MS", "200")
        .set("CI_PROJECT_PATH", "prova/kesinti")
        .set("CI_PROJECT_ID", "4444");
    let mut ch = s5.command(&["start"]).stdout(std::process::Stdio::null()).spawn()?;
    std::thread::sleep(Duration::from_millis(2200));
    server.stop();
    std::thread::sleep(Duration::from_millis(1500));
    server.start()?;
    ch.wait()?;
    let up = s5.run(&["upload"])?;
    let fin = s5.run(&["finish"])?;
    let rid: i64 = serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(proj3.join(".ulak/run.json"))?)?["run_id"]
        .as_i64()
        .unwrap();
    let run = get_json(&format!("{}/api/runs/{rid}", server.url()))?;
    ck.check(
        "SW-2.6",
        "kesintiden sonra hiçbir sonuç eksik ya da çift değil",
        up.code == 0 && fin.code == 0 && run["kosum"]["total"] == 7 && total_attempts(&run) == 11,
        format!("{}\n{}\n{}", up.text, fin.text, run["kosum"]),
    );

    println!("\n-- Sunucu yokken yükleme kuyruğa alınır, --resume ile gönderilir");
    let proj4 = project_copy(root, "proje4")?;
    copy_dir(&sample_dir(), &proj4.join("target/allure-results"))?;
    let mut s6 = Ulak::new(&ulak_path, &proj4, &server.url());
    s6.set("ULAK_RETRY_MAX", "1")
        .set("ULAK_RETRY_BASE_MS", "100")
        .set("CI_PROJECT_PATH", "prova/kuyruk")
        .set("CI_PROJECT_ID", "4545");
    server.stop();
    let up = s6.run(&["upload"])?;
    let queued = std::fs::read_dir(proj4.join(".ulak/queue")).map(|r| r.count()).unwrap_or(0);
    ck.check(
        "SW-2.6",
        "ulaşılamayınca kuyruğa yazılır",
        up.code == 1 && queued == 2 && up.text.contains("--resume"),
        &up.text,
    );
    server.start()?;
    let rs = s6.run(&["upload", "--resume"])?;
    let queued = std::fs::read_dir(proj4.join(".ulak/queue")).map(|r| r.count()).unwrap_or(0);
    let list = get_json(&format!("{}/api/runs", server.url()))?;
    let found = list["kosumlar"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["project_path"] == "prova/kuyruk" && r["total"] == 7);
    ck.check(
        "SW-2.6",
        "--resume kuyruğu gönderir",
        rs.code == 0 && queued == 0 && found,
        &rs.text,
    );

    senaryo_filtresi(&mut ck, &server, &ulak_path, root)?;
    sirali_kosu(&mut ck, &server, &ulak_path, root)?;
    #[cfg(unix)]
    is_iptali(&mut ck, &server, &ulak_path, root)?;
    artifact_kurtarma(&mut ck, &server, &ulak_path, root)?;
    extra_steps(&mut ck, &server, &ulak_path, root)?;

    server.stop();
    std::process::exit(ck.result());
}

/// Sahte OpenCode: ULAK_FAKE_MODE'a göre test kodunu değiştirir.
fn fake_opencode() -> i32 {
    let mode = std::env::var("ULAK_FAKE_MODE").unwrap_or_else(|_| "ok".into());
    let prompt = std::fs::read_to_string(std::env::var("ULAK_FIX_PROMPT_FILE").unwrap_or_default()).unwrap_or_default();
    let steps = Path::new("src/test/java/com/ornek/test/GirisAdimlari.java");
    let mut code = std::fs::read_to_string(steps).unwrap();
    match mode.as_str() {
        "nochange" => {}
        "assert" => {
            code = code.replace(
                "assertEquals(beklenen, mesaj.getText());",
                "assertTrue(mesaj.getText().contains(beklenen));",
            )
        }
        _ => code = code.replace("robot.clickOn(\"#sifremiUnuttum\");", "robot.clickOn(\"#girisButonu\");"),
    }
    std::fs::write(steps, code).unwrap();
    if mode == "outside" {
        let pom = std::fs::read_to_string("pom.xml").unwrap();
        std::fs::write(
            "pom.xml",
            pom.replace("<rerun.count>1</rerun.count>", "<rerun.count>5</rerun.count>"),
        )
        .unwrap();
    }
    println!(
        "istem {} karakter, ekran görüntüsü: {}",
        prompt.len(),
        prompt.contains("Ekran görüntüsü")
    );
    println!("ULAK_OZET: #sifremiUnuttum seçicisi olmayan bir düğümü arıyordu");
    println!("ULAK_TRIAGE: {{\"category\": \"test_kodu\", \"reason\": \"Seçici yanlış\", \"confidence\": 0.9}}");
    0
}

/// Sahte salt okunur ajan: karar yazar; `yaz` modunda kuralı bozup dosya değiştirir.
fn fake_degerlendir() -> i32 {
    if std::env::var("ULAK_FAKE_MODE").as_deref() == Ok("asili") {
        // gerçek ajan sarmalayıcıyla başlar (ör. `.cmd` → node): çıktı borusunu torun süreç de tutar
        let _ = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("fake-asili-torun")
            .spawn();
        std::thread::sleep(std::time::Duration::from_secs(30));
    }
    if std::env::var("ULAK_FAKE_MODE").as_deref() == Ok("yaz") {
        std::fs::write("src/test/ajan-yazdi.txt", "salt okunur değil").unwrap();
    }
    println!("ULAK_OZET: seçici sahne ağacında yok");
    println!("ULAK_TRIAGE: {{\"category\": \"test_kodu\", \"reason\": \"Seçici sahne ağacında yok\", \"confidence\": 0.9}}");
    0
}

/// Sahte GitLab MR ucu: her POST'u kaydeder, iid döner.
fn fake_gitlab() -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{BufRead, BufReader, Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let got = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let g = got.clone();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut len = 0usize;
            let mut line = String::new();
            loop {
                line.clear();
                if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; len];
            let _ = r.read_exact(&mut body);
            let n = {
                let mut v = g.lock().unwrap();
                v.push(String::from_utf8_lossy(&body).to_string());
                v.len()
            };
            let resp =
                format!("{{\"iid\": {n}, \"web_url\": \"https://gitlab.sirket.local/prova/ornek-test-projesi/-/merge_requests/{n}\"}}");
            let mut w = s;
            let _ = write!(
                w,
                "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                resp.len()
            );
        }
    });
    (port, got)
}

/// GitLab MR webhook'u: MR kapandı/birleşti (divan açık MR sayımını günceller).
fn mr_closed(server: &Server, iid: usize) -> Result<()> {
    let body = format!(
        r#"{{"object_kind":"merge_request","object_attributes":{{"iid":{iid},"state":"closed"}},"project":{{"id":4242,"path_with_namespace":"prova/ornek-test-projesi"}}}}"#
    );
    let (st, _, b) = post(
        &format!("{}/api/gitlab/webhook", server.url()),
        &[("x-gitlab-token", "prova-webhook"), ("content-type", "application/json")],
        body.as_bytes(),
    )?;
    anyhow::ensure!((200..300).contains(&st), "webhook {st}: {b}");
    Ok(())
}

fn sh(dir: &Path, args: &[&str]) -> Result<String> {
    let o = std::process::Command::new("git").args(args).current_dir(dir).output()?;
    anyhow::ensure!(o.status.success(), "git {:?}: {}", args, String::from_utf8_lossy(&o.stderr));
    Ok(String::from_utf8_lossy(&o.stdout).to_string())
}

/// SW-3.5: test işinin artifact'ı (`.ulak/`, `target/allure-results`) report işine gelmedi; report işi
/// temiz checkout'ta koşumu pipeline'dan bulur. Koşum hâlâ "çalışıyor"sa "yarıda kesildi" yapar.
fn artifact_kurtarma(ck: &mut Checks, server: &Server, ulak: &Path, root: &Path) -> Result<()> {
    println!("\n-- report işi: test işinin artifact'ı yok");
    let test = project_copy(root, "proje-artifactsiz-test")?;
    let mut t = Ulak::new(ulak, &test, &server.url());
    t.set("CI_PIPELINE_ID", "9191")
        .set("CI_PROJECT_PATH", "prova/artifactsiz")
        .set("CI_PROJECT_ID", "4949");
    // test işi koşumu açtı, sonra yarıda kaldı (ulak bitiremedi)
    let o = t.run(&["start", "--no-tests"])?;
    let rid = serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(test.join(".ulak/run.json"))?)?["run_id"]
        .as_i64()
        .unwrap_or(0);
    // report işi: temiz checkout, artifact yok
    let rapor = project_copy(root, "proje-artifactsiz-rapor")?;
    let mut r = Ulak::new(ulak, &rapor, &server.url());
    r.set("CI_PIPELINE_ID", "9191")
        .set("CI_PROJECT_PATH", "prova/artifactsiz")
        .set("CI_PROJECT_ID", "4949");
    let up = r.run(&["upload"])?;
    let fin = r.run(&["finish"])?;
    let run = get_json(&format!("{}/api/runs/{rid}", server.url()))?;
    ck.check(
        "SW-3.5",
        "artifact yoksa report işi koşumu pipeline'dan bulur ve 'yarıda kesildi' yapar (422 yerine)",
        o.code == 0
            && rid > 0
            && up.code == 0
            && fin.code == 0
            && up.text.contains(&format!("koşum #{rid} divan'da bulundu"))
            && run["kosum"]["status"] == "interrupted",
        format!("{} / {} / {}", up.text, fin.text, run["kosum"]["status"]),
    );
    // fix işi de (değerlendirme) koşumu test işinden almadan bulur
    let fixdir = project_copy(root, "proje-artifactsiz-fix")?;
    let mut f = Ulak::new(ulak, &fixdir, &server.url());
    f.set("CI_PIPELINE_ID", "9191")
        .set("CI_PROJECT_PATH", "prova/artifactsiz")
        .set("CI_PROJECT_ID", "4949")
        .set("ULAK_FIX_AGENT", "opencode")
        .set("ULAK_OPENCODE_BIN", "yok-boyle-bir-ajan");
    let d = f.run(&["degerlendir"])?;
    ck.check(
        "SW-3.5",
        "fix işi: test işinden koşum bilgisi gelmese de pipeline'ın koşumu bulunur",
        d.text.contains(&format!("koşumu #{rid} divan'dan bulundu")),
        &d.text,
    );
    // hiç koşum yoksa açık mesaj
    let bos = project_copy(root, "proje-artifactsiz-bos")?;
    let mut b = Ulak::new(ulak, &bos, &server.url());
    b.set("CI_PIPELINE_ID", "9292")
        .set("CI_PROJECT_PATH", "prova/artifactsiz")
        .set("CI_PROJECT_ID", "4949");
    let up = b.run(&["upload"])?;
    ck.check(
        "SW-3.5",
        "ne artifact ne koşum varsa report işi anlaşılır mesajla düşer",
        up.code == 1 && up.text.contains("test işinden sonuç gelmedi"),
        &up.text,
    );
    Ok(())
}

/// SW-1.8: GitLab işi iptal edince runner iş kabuğunu öldürür; ulak bunu anlayıp testleri (ve
/// torunlarını) kapatmalı, koşumu "yarıda kesildi" yapmalı. Kabuk SIGKILL ile öldürülür: ulak'a sinyal gitmez.
#[cfg(unix)]
fn is_iptali(ck: &mut Checks, server: &Server, ulak: &Path, root: &Path) -> Result<()> {
    println!("\n-- GitLab iş iptali: iş kabuğu öldürülür");
    let proj = project_copy(root, "proje-iptal")?;
    let u = Ulak::new(ulak, &proj, &server.url());
    // örnek sonuçlar 4 sn arayla: test uzun sürer
    let komut = fake_cmd(&sample_dir(), 4000, &root.join("env-iptal.json"), "");
    let mut kabuk = std::process::Command::new("sh");
    kabuk
        .args(["-c", &format!("\"{}\" start", ulak.display())])
        .current_dir(&proj)
        .env("ULAK_TEST_COMMAND", &komut)
        .env("ULAK_FORCE_MAVEN_ARGS", "1")
        .env("ULAK_XVFB", "off")
        .env("CI_PROJECT_PATH", "prova/iptal")
        .env("CI_PROJECT_ID", "4848")
        .stdout(std::fs::File::create(root.join("iptal.log"))?)
        .stderr(std::process::Stdio::null());
    for (k, v) in &u.env {
        if k != "CI_PROJECT_PATH" && k != "CI_PROJECT_ID" {
            kabuk.env(k, v);
        }
    }
    let mut kabuk = kabuk.spawn()?;
    // koşum açılıp testler başlayana kadar
    let mut rid = 0;
    for _ in 0..100 {
        std::thread::sleep(std::time::Duration::from_millis(200));
        if let Ok(t) = std::fs::read_to_string(proj.join(".ulak/run.json")) {
            rid = serde_json::from_str::<serde_json::Value>(&t)?["run_id"].as_i64().unwrap_or(0);
            if rid > 0 && sahte_test_kosuyor(&proj) {
                break;
            }
        }
    }
    let _ = kabuk.kill();
    let _ = kabuk.wait();
    let mut kapandi = false;
    for _ in 0..75 {
        std::thread::sleep(std::time::Duration::from_millis(200));
        if !sahte_test_kosuyor(&proj) && !surec_var(&format!("{} start", ulak.display()), &proj) {
            kapandi = true;
            break;
        }
    }
    let run = get_json(&format!("{}/api/runs/{rid}", server.url()))?;
    ck.check(
        "SW-1.8",
        "iş kabuğu öldürülünce ulak testleri kapatır ve çıkar (sahipsiz test kalmaz)",
        rid > 0 && kapandi,
        format!("koşum {rid}, kapandı: {kapandi}"),
    );
    ck.check(
        "SW-1.8",
        "iptal edilen koşum divan'da 'yarıda kesildi'",
        run["kosum"]["status"] == "interrupted",
        format!(
            "{} · {}",
            run["kosum"]["status"],
            std::fs::read_to_string(root.join("iptal.log")).unwrap_or_default()
        ),
    );
    Ok(())
}

/// Bu projenin çalışma klasöründe koşan sahte test süreci var mı (`/proc/*/cwd`).
#[cfg(unix)]
fn sahte_test_kosuyor(proj: &Path) -> bool {
    surec_var("fake-tests", proj)
}

#[cfg(unix)]
fn surec_var(parca: &str, proj: &Path) -> bool {
    let hedef = std::fs::canonicalize(proj).unwrap_or_else(|_| proj.to_path_buf());
    std::fs::read_dir("/proc")
        .map(|rd| {
            rd.flatten().any(|e| {
                let cmd = std::fs::read(e.path().join("cmdline")).unwrap_or_default();
                let cmd = String::from_utf8_lossy(&cmd).replace('\0', " ");
                let durum = std::fs::read_to_string(e.path().join("stat")).unwrap_or_default();
                cmd.contains(parca) && !durum.contains(") Z ") && std::fs::read_link(e.path().join("cwd")).is_ok_and(|c| c == hedef)
            })
        })
        .unwrap_or(false)
}

/// SW-3.7: `ULAK_SIRA=on`: senaryolar tek JVM'de ULAK_TAGS sırasıyla koşar; ulak Maven'a parça
/// dosyasını ve SiraliKosucuTest'i verir, Cucumber tag filtresini ve surefire tekrarını vermez.
fn sirali_kosu(ck: &mut Checks, server: &Server, ulak: &Path, root: &Path) -> Result<()> {
    println!("\n-- Sıralı koşu (ULAK_SIRA, tek JVM)");
    let proj = project_copy(root, "proje-sira")?;
    let env_out = root.join("env-sira.json");
    let mut s = Ulak::new(ulak, &proj, &server.url());
    s.set("ULAK_TEST_COMMAND", fake_cmd(&sample_dir(), 0, &env_out, ""))
        .set("ULAK_FORCE_MAVEN_ARGS", "1")
        .set("ULAK_XVFB", "off")
        .set("ULAK_SIRA", "on")
        .set("ULAK_TAGS", "@DOORS-1005 or @giris")
        .set("CI_PROJECT_PATH", "prova/sira")
        .set("CI_PROJECT_ID", "4747");
    let pf = s.run(&["preflight"])?;
    ck.check(
        "SW-3.7",
        "preflight sıralı koşucunun test projesinde olduğunu görür",
        pf.text.contains("Sıralı koşucu (SiraliKosucu) ekli"),
        &pf.text,
    );
    let o = s.run(&["start"])?;
    let info: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&env_out)?)?;
    let args: Vec<String> = info["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap_or("").to_string())
        .collect();
    let var = |on: &str| args.iter().any(|a| a.starts_with(on));
    ck.check(
        "SW-3.7",
        "Maven'a sıra dosyası ve SiraliKosucuTest gider; tag filtresi, surefire tekrarı ve SiraliKosucu tekrarı gitmez, retry.count'a dokunulmaz",
        var("-Dulak.sira.dosya=")
            && var("-Dtest=SiraliKosucuTest")
            && var("-Drerun.count=0")
            && var("-Dulak.sira.tekrar=0")
            && !var("-Dretry.count=")
            && !var("-Dcucumber.filter.tags="),
        args.join(" "),
    );
    let sira = std::fs::read_to_string(proj.join(".ulak/sira.txt")).unwrap_or_default();
    ck.check(
        "SW-3.7",
        "parçalar yazılış sırasıyla; sonraki parça öncekini dışarıda bırakır",
        sira.lines().collect::<Vec<_>>() == ["(@DOORS-1005)", "(@giris) and not ((@DOORS-1005))"],
        &sira,
    );
    ck.check(
        "SW-3.7",
        "ulak start logunda koşu sırası",
        o.text.contains("sıralı koşu (tek JVM, ULAK_SIRA): 1) @DOORS-1005  2) @giris"),
        o.text.lines().find(|l| l.contains("sıralı")).unwrap_or("satır yok"),
    );
    // sınıf yoksa preflight uyarır (hiçbir senaryo koşmazdı)
    let proj2 = project_copy(root, "proje-sira-yok")?;
    for ad in ["SiraliKosucu.java", "SiraliKosucuTest.java"] {
        let _ = std::fs::remove_file(proj2.join("src/test/java/com/ornek/test").join(ad));
    }
    let mut s2 = Ulak::new(ulak, &proj2, &server.url());
    s2.set("ULAK_SIRA", "on");
    let pf2 = s2.run(&["preflight"])?;
    ck.check(
        "SW-3.7",
        "ULAK_SIRA=on ama SiraliKosucu yoksa preflight uyarır",
        pf2.text.contains("ULAK_SIRA=on ama test projesinde SiraliKosucu yok"),
        &pf2.text,
    );
    Ok(())
}

/// SW-7.2: auto-fix pipeline'ı (`ulak fix` push'ta `ULAK_SENARYO` verir): `ulak start` yalnızca o
/// senaryoyu bekler ve Maven'a ad filtresi verir; features.txt ve ULAK_TAGS kullanılmaz.
fn senaryo_filtresi(ck: &mut Checks, server: &Server, ulak: &Path, root: &Path) -> Result<()> {
    println!("\n-- auto-fix pipeline'ı: yalnızca düzeltilen senaryo (ULAK_SENARYO)");
    let proj = project_copy(root, "proje-senaryo")?;
    let env_out = root.join("env-senaryo.json");
    let mut s = Ulak::new(ulak, &proj, &server.url());
    s.set("ULAK_TEST_COMMAND", fake_cmd(&sample_dir(), 0, &env_out, ""))
        .set("ULAK_FORCE_MAVEN_ARGS", "1")
        .set("ULAK_XVFB", "off")
        .set("ULAK_SENARYO", "Yanlış şifrede özel mesaj")
        .set("CI_COMMIT_BRANCH", "auto-fix/run-1-yanlis-sifre")
        .set("CI_PROJECT_PATH", "prova/senaryo")
        .set("CI_PROJECT_ID", "4646")
        .set("UYGULAMA_SURUMU", "9.9.9")
        .set("UYGULAMA_ADI", "Kontrol Yazılımı");
    let o = s.run(&["start"])?;
    let rid = serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(proj.join(".ulak/run.json"))?)?["run_id"]
        .as_i64()
        .unwrap_or(0);
    let run = get_json(&format!("{}/api/runs/{rid}", server.url()))?;
    ck.check(
        "SW-4.3",
        "UYGULAMA_SURUMU koşumla divan'a gider",
        run["kosum"]["app_version"] == "9.9.9",
        run["kosum"].to_string(),
    );
    ck.check(
        "SW-5.1",
        "UYGULAMA_ADI koşumla divan'a gider (dışa açık rapor yazılım adı + sürüm başına)",
        run["kosum"]["app_name"] == "Kontrol Yazılımı",
        run["kosum"]["app_name"].to_string(),
    );
    ck.check(
        "SW-4.3",
        "ulak start logunda yazılım adı, uygulama sürümü ve kaynağı",
        o.text
            .contains("yazılım: Kontrol Yazılımı · uygulama sürümü: 9.9.9 (UYGULAMA_SURUMU)"),
        o.text.lines().find(|l| l.contains("uygulama sürümü")).unwrap_or("satır yok"),
    );
    let (_, sayfa) = rehearse::get(&format!("{}/runs/{rid}", server.url()))?;
    let (_, pano) = rehearse::get(&format!("{}/panel", server.url()))?;
    ck.check(
        "SW-4.3",
        "CI değişkenindeki uygulama sürümü dashboard'da ve koşum sayfasında görünür",
        sayfa.contains("Uygulama <b>9.9.9</b>") && pano.contains("<th>Uygulama</th>") && pano.contains("<b>9.9.9</b>"),
        format!("koşum: {}, dashboard: {}", sayfa.contains("9.9.9"), pano.contains("9.9.9")),
    );
    // değişken boşsa pom.xml'deki <uygulama.version>
    let proj2 = project_copy(root, "proje-pom-surum")?;
    let pom = std::fs::read_to_string(proj2.join("pom.xml"))?;
    let pom = pom.replacen("<properties>", "<properties>\n    <uygulama.version>4.2.0</uygulama.version>", 1);
    std::fs::write(proj2.join("pom.xml"), pom)?;
    let mut s2 = Ulak::new(ulak, &proj2, &server.url());
    s2.set("ULAK_TEST_COMMAND", fake_cmd(&sample_dir(), 0, &root.join("env-pom.json"), ""))
        .set("ULAK_FORCE_MAVEN_ARGS", "1")
        .set("ULAK_XVFB", "off")
        .set("CI_PROJECT_PATH", "prova/pom-surum")
        .set("CI_PROJECT_ID", "4747");
    let o2 = s2.run(&["start"])?;
    let rid2 = serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(proj2.join(".ulak/run.json"))?)?["run_id"]
        .as_i64()
        .unwrap_or(0);
    let run2 = get_json(&format!("{}/api/runs/{rid2}", server.url()))?;
    ck.check(
        "SW-4.3",
        "UYGULAMA_SURUMU boşsa pom.xml'deki sürüm gönderilir",
        run2["kosum"]["app_version"] == "4.2.0" && o2.text.contains("uygulama sürümü: 4.2.0 (pom.xml)"),
        run2["kosum"]["app_version"].to_string(),
    );
    let info: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&env_out).unwrap_or("{}".into()))?;
    let args: Vec<String> = info["args"]
        .as_array()
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    ck.check(
        "SW-7.2",
        "ULAK_SENARYO: yalnızca o senaryo beklenir ve Maven'a ad filtresi gider (features.txt yok sayılır)",
        o.text.contains("1 senaryo bekleniyor")
            && args
                .iter()
                .any(|a| a.starts_with("-Dcucumber.filter.name=^Yanl") && a.ends_with("mesaj$"))
            && !args.iter().any(|a| a.starts_with("-Dcucumber.filter.tags")),
        format!("{}\n{args:?}", o.text),
    );
    Ok(())
}

/// Self-healing (SW-7.2, 9.4, 7.3, 4.4, 5.4): sahte OpenCode + sahte GitLab + yerel git deposu.
fn extra_steps(ck: &mut Checks, server: &Server, ulak: &Path, root: &Path) -> Result<()> {
    println!("\n-- Fix işi: ulak fix (sahte OpenCode ve GitLab)");
    if std::process::Command::new("git").arg("--version").output().is_err() {
        println!("  [ATLANDI] SW-7.2  git bulunamadı");
        return Ok(());
    }
    let list = get_json(&format!("{}/api/runs", server.url()))?;
    let run_id = list["kosumlar"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["project_path"] == "prova/ornek-test-projesi")
        .map(|r| r["id"].as_i64().unwrap())
        .min()
        .unwrap();
    let proj = project_copy(root, "fix-proje")?;
    let bare = root.join("uzak.git");
    sh(root, &["init", "-q", "--bare", bare.to_str().unwrap()])?;
    // GitLab gibi push seçeneklerini (ci.variable) kabul eden uzak depo; kanca seçenekleri kaydeder
    sh(&bare, &["config", "receive.advertisePushOptions", "true"])?;
    let secenek_kaydi = root.join("push-secenekleri.txt");
    if !cfg!(windows) {
        let kanca = bare.join("hooks").join("pre-receive");
        std::fs::write(
            &kanca,
            format!(
                "#!/bin/sh\ni=0\nwhile [ $i -lt \"${{GIT_PUSH_OPTION_COUNT:-0}}\" ]; do eval \"echo \\\"\\$GIT_PUSH_OPTION_$i\\\"\"; i=$((i+1)); done >> '{}'\n",
                secenek_kaydi.display()
            ),
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&kanca, std::fs::Permissions::from_mode(0o755))?;
        }
    }
    sh(&proj, &["init", "-q", "-b", "main"])?;
    std::fs::write(proj.join(".gitignore"), "target/\n.ulak/\nulak\nulak.exe\nulak.env\n")?;
    sh(&proj, &["add", "-A"])?;
    sh(&proj, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "ilk"])?;
    // MR açılınca senaryo `acik-mr` olur ve değerlendirilmez: fix adımlarından önce koşar
    evaluation_steps(ck, server, ulak, &proj, run_id)?;
    let (gl_port, mrs) = fake_gitlab();
    let mut s = Ulak::new(ulak, &proj, &server.url());
    s.set("ULAK_RUN_ID", run_id.to_string())
        .set(
            "ULAK_OPENCODE_CMD",
            format!("\"{}\" fake-opencode {{istem}}", exe("rehearse").display()),
        )
        .set("ULAK_FIX_VALIDATE_CMD", format!("\"{}\" fake-validate", exe("rehearse").display()))
        .set("ULAK_XVFB", "off")
        .set("ULAK_GITLAB_API", format!("http://127.0.0.1:{gl_port}/api/v4"))
        .set("ULAK_FIX_TOKEN", "sahte-fix-token")
        .set("ULAK_PUSH_REMOTE", bare.to_str().unwrap())
        .set("ULAK_FIX_PIPELINE", "senaryo")
        .set("ULAK_REPORT_URL", format!("{}/runs/{run_id}", server.url()));
    let o = s.run(&["fix"])?;
    if !cfg!(windows) {
        let kayit = std::fs::read_to_string(&secenek_kaydi).unwrap_or_default();
        ck.check(
            "SW-7.2",
            "auto-fix push'u pipeline'a yalnızca düzeltilen senaryoyu verir (ci.variable)",
            kayit.contains("ci.variable=ULAK_FIX_PIPELINE=on")
                && (kayit.contains("ci.variable=ULAK_TAGS=@") || kayit.contains("ci.variable=ULAK_SENARYO=")),
            format!("{kayit}\n{}", o.text),
        );
    }
    let branches = sh(&bare, &["branch", "--list"]).unwrap_or_default();
    let mr = mrs.lock().unwrap().first().cloned().unwrap_or_default();
    let mrv: serde_json::Value = serde_json::from_str(&mr).unwrap_or_default();
    ck.check(
        "SW-7.2",
        "test kodu düzeltilir, auto-fix branch'i push edilir, MR açılır",
        o.code == 0 && branches.contains("auto-fix/run-") && o.text.contains("MR açıldı: !1"),
        format!("{}\n{branches}", o.text),
    );
    ck.check(
        "SW-7.2",
        "doğrulama geçince MR Draft değil",
        !mrv["title"].as_str().unwrap_or("Draft").starts_with("Draft"),
        &mr,
    );
    ck.check(
        "SW-5.4",
        "rapor linki MR açıklamasında",
        mrv["description"].as_str().unwrap_or("").contains(&format!("/runs/{run_id}")),
        &mr,
    );
    let diff = sh(&bare, &["log", "-p", "-1", "--all", "--", "src/test"]).unwrap_or_default();
    ck.check(
        "SW-7.2",
        "değişiklik yalnızca src/test altında",
        diff.contains("#girisButonu") && !diff.contains("pom.xml"),
        &diff,
    );
    let baslik = sh(&bare, &["log", "-1", "--all", "--format=%s"]).unwrap_or_default();
    ck.check(
        "SW-7.2",
        "doğrulanan düzeltmenin commit başlığı işaretsiz",
        baslik.trim().starts_with("auto-fix: "),
        &baslik,
    );
    let (_, html) = get(&format!("{}/runs/{run_id}", server.url()))?;
    ck.check(
        "SW-4.4",
        "raporda düzeltme kutusu ve OpenCode !MR rozeti",
        html.contains("OpenCode düzeltmeleri") && html.contains("OpenCode !1"),
        "",
    );
    ck.check(
        "SW-7.3",
        "fix-result rapora yazıldı (OpenCode triage önerisi dahil)",
        html.contains("Test kodu hatası"),
        "",
    );

    // MR birleşmeden ertesi gece: aynı senaryo için yeni MR açılmaz
    let before = mrs.lock().unwrap().len();
    let o = s.run(&["fix"])?;
    ck.check(
        "SW-7.2",
        "açık auto-fix MR'ı olan senaryo için tekrar MR açılmaz",
        o.text.contains("hedef: acik-mr") && mrs.lock().unwrap().len() == before,
        &o.text,
    );
    mr_closed(server, 1)?;

    s.set("ULAK_FAKE_VALIDATE", "fail");
    // push seçeneklerini desteklemeyen sunucu: düzeltme yine push edilir
    sh(&bare, &["config", "receive.advertisePushOptions", "false"])?;
    let o = s.run(&["fix"])?;
    let mr = mrs.lock().unwrap().get(1).cloned().unwrap_or_default();
    let mrv: serde_json::Value = serde_json::from_str(&mr).unwrap_or_default();
    ck.check(
        "SW-7.2",
        "doğrulama geçmezse Draft MR",
        mrv["title"].as_str().unwrap_or("").starts_with("Draft:"),
        format!("{}\n{mr}", o.text),
    );
    let baslik = sh(&bare, &["log", "-1", "--all", "--format=%s"]).unwrap_or_default();
    ck.check(
        "SW-7.2",
        "doğrulama geçmezse commit başlığı \"auto-fix (doğrulanmadı)\"",
        baslik.trim().starts_with("auto-fix (doğrulanmadı): "),
        &baslik,
    );
    ck.check(
        "SW-7.2",
        "sunucu push seçeneklerini kabul etmezse değişkensiz push edilir",
        o.text.contains("kabul etmedi") && !mr.is_empty(),
        &o.text,
    );

    mr_closed(server, 2)?;
    s.set("ULAK_FAKE_VALIDATE", "ok").set("ULAK_FAKE_MODE", "outside");
    let before = mrs.lock().unwrap().len();
    let o = s.run(&["fix"])?;
    let clean = sh(&proj, &["status", "--porcelain"]).unwrap_or_default();
    ck.check(
        "SW-9.4",
        "izinli yolların dışındaki değişiklik reddedilir",
        o.text.contains("REDDEDİLDİ") && mrs.lock().unwrap().len() == before && clean.trim().is_empty(),
        format!("{}\n{clean}", o.text),
    );

    s.set("ULAK_FAKE_MODE", "assert");
    s.run(&["fix"])?;
    let mr = mrs.lock().unwrap().last().cloned().unwrap_or_default();
    ck.check(
        "SW-9.4",
        "assertion değiştiren düzeltmede MR'a uyarı eklenir",
        mr.contains("assertion"),
        &mr,
    );
    let (_, html) = get(&format!("{}/runs/{run_id}", server.url()))?;
    ck.check(
        "SW-9.4",
        "reddedilen deneme raporda görünür",
        html.contains("Reddedildi (koruma)"),
        "",
    );

    // divan'daki senaryo düğmesi: ULAK_FIX_SCENARIO_ID ile yalnızca o senaryo (hedefi jira olsa da)
    let run = get_json(&format!("{}/api/runs/{run_id}", server.url()))?;
    let sid = run["senaryolar"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["senaryo"]["name"] == "Yanlış şifrede özel mesaj")
        .and_then(|x| x["senaryo"]["id"].as_i64())
        .unwrap_or(0);
    s.set("ULAK_FAKE_MODE", "normal").set("ULAK_FIX_SCENARIO_ID", sid.to_string());
    let o = s.run(&["fix"])?;
    ck.check(
        "SW-7.4",
        "senaryo düğmesi: yalnızca seçilen senaryo düzeltilir",
        o.text.contains("yalnızca seçilen senaryo")
            && o.text.contains("OpenCode denemesi: Yanlış şifrede özel mesaj")
            && !o.text.contains("OpenCode denemesi: Şifremi unuttum"),
        &o.text,
    );
    Ok(())
}

/// LLM değerlendirmesi (SW-4.5): sahte salt okunur ajan; `ulak fix`in yanında tek başına da çalışır.
fn evaluation_steps(ck: &mut Checks, server: &Server, ulak: &Path, proj: &Path, run_id: i64) -> Result<()> {
    println!("\n-- LLM değerlendirmesi: ulak degerlendir (sahte ajan)");
    let mut s = Ulak::new(ulak, proj, &server.url());
    s.set("ULAK_RUN_ID", run_id.to_string()).set(
        "ULAK_DEGERLENDIR_CMD",
        format!("\"{}\" fake-degerlendir {{istem}}", exe("rehearse").display()),
    );
    s.set("ULAK_FAKE_MODE", "yaz");
    let o = s.run(&["degerlendir"])?;
    let dirty = sh(proj, &["status", "--porcelain"]).unwrap_or_default();
    ck.check(
        "SW-4.5",
        "dosya değiştiren ajanın kararı kullanılmaz, değişiklik geri alınır",
        o.code == 0 && o.text.contains("REDDEDİLDİ") && !o.text.contains("karar:") && !dirty.contains("ajan-yazdi"),
        format!("{}\n{dirty}", o.text),
    );
    s.set("ULAK_FAKE_MODE", "normal");
    let attempts_before = get(&format!("{}/runs/{run_id}", server.url()))?
        .1
        .matches("class=\"duzeltme")
        .count();
    let o = s.run(&["degerlendir"])?;
    let (_, html) = get(&format!("{}/runs/{run_id}", server.url()))?;
    ck.check(
        "SW-4.5",
        "ajan kararı rapora LLM kaynağıyla yazılır",
        o.code == 0 && o.text.contains("karar: \"test_kodu\"") && html.contains("LLM"),
        &o.text,
    );
    ck.check(
        "SW-4.5",
        "değerlendirme düzeltme denemesi sayılmaz",
        html.matches("class=\"duzeltme").count() == attempts_before,
        "",
    );
    let torun = std::env::temp_dir().join(format!("ulak-asili-torun-{}", std::process::id()));
    let _ = std::fs::remove_file(&torun);
    s.set("ULAK_FAKE_MODE", "asili")
        .set("ULAK_DEGERLENDIR_TIMEOUT", "1")
        .set("ULAK_ART_ARDA_ZAMAN_ASIMI", "2")
        .set("ULAK_FAKE_TORUN_DOSYASI", torun.display().to_string());
    let t = std::time::Instant::now();
    let o = s.run(&["degerlendir"])?;
    let sure = t.elapsed().as_secs();
    let sorulan = o.text.matches("LLM değerlendirmesi:").count();
    ck.check(
        "SW-4.5",
        "zaman aşımında senaryo atlanır (iş kilitlenmez), kural kararı kalır, ayarlar logda",
        o.code == 0
            && o.text.matches("zaman aşımı (1 sn), atlandı:").count() == sorulan
            && sorulan >= 1
            && o.text.contains("ULAK_DEGERLENDIR_MAX=sınırsız")
            && o.text.contains("özet:")
            && sure < 20,
        format!("{sure} sn\n{}", o.text),
    );
    s.set("ULAK_ART_ARDA_ZAMAN_ASIMI", "3");
    // torun yaşıyorsa başlamasından 4 sn sonra dosyayı yazar
    std::thread::sleep(std::time::Duration::from_secs(6u64.saturating_sub(sure)));
    ck.check(
        "SW-4.5",
        "zaman aşımında ajanın başlattığı alt süreçler de sonlandırılır",
        !torun.exists(),
        "",
    );
    let _ = std::fs::remove_file(&torun);
    s.set("ULAK_FAKE_MODE", "normal").set("ULAK_DEGERLENDIR_TIMEOUT", "60");
    s.set("ULAK_FIX", "off");
    let o = s.run(&["degerlendir"])?;
    ck.check(
        "SW-4.5",
        "ULAK_FIX=off değerlendirmeyi de kapatır",
        o.code == 0 && o.text.contains("LLM değerlendirmesi kapalı"),
        &o.text,
    );
    s.set("ULAK_DEGERLENDIR", "on");
    let o = s.run(&["degerlendir"])?;
    ck.check(
        "SW-4.5",
        "ULAK_DEGERLENDIR=on ile yalnızca değerlendirme çalışır",
        o.code == 0 && o.text.contains("değerlendirme bitti"),
        &o.text,
    );
    Ok(())
}
