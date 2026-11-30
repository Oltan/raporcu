//! GitLab işi iptal edilince (ya da zaman aşımına uğrayınca) ulak'ın ve başlattığı süreçlerin
//! (Maven, test JVM'i, Xvfb, kod ajanı, `ulak watch`) kapanması.
//!
//! GitLab runner iptalde çoğu zaman yalnızca işin kabuğunu (bash / PowerShell) öldürür; ulak ve
//! altındakiler sahipsiz kalıp koşmaya devam ederdi. İki yoldan anlaşılır:
//! - sinyal: SIGTERM / SIGINT / SIGHUP (Windows: Ctrl-C, Ctrl-Break, pencere kapanması);
//! - üst süreç (iş kabuğu) kapandı: birkaç saniyede bir bakılır (`ULAK_UST_SUREC_IZLE=off` kapatır).
//!
//! İkisinde de kayıtlı alt süreçlerin bütün ağacı sonlandırılır, koşum açıksa divan'a "yarıda kesildi"
//! bildirilir ve ulak 130 koduyla çıkar.

use crate::ctx::{env, say};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// İptal çıkış kodu (kabuk geleneği: 128 + SIGINT).
pub const EXIT_IPTAL: i32 = 130;

static COCUKLAR: Mutex<Vec<u32>> = Mutex::new(Vec::new());
/// (sunucu, token, koşum) — koşum açıldıktan sonra iptalde divan'a bildirmek için
static KOSUM: Mutex<Option<(String, String, i64)>> = Mutex::new(None);
static BASLADI: AtomicBool = AtomicBool::new(false);
static IPTAL_EDILIYOR: AtomicBool = AtomicBool::new(false);

/// İptalde sonlandırılacak alt süreç (ağacıyla birlikte).
pub fn kaydet(pid: u32) {
    COCUKLAR.lock().unwrap().push(pid);
}

pub fn birak(pid: u32) {
    COCUKLAR.lock().unwrap().retain(|p| *p != pid);
}

/// Koşum açıldı: iptalde divan'a `interrupted` gönderilir.
pub fn kosum(server: &str, token: &str, run_id: i64) {
    *KOSUM.lock().unwrap() = Some((server.to_string(), token.to_string(), run_id));
}

/// Sinyal yakalayıcıyı ve üst süreç bekçisini kurar (bir kez).
pub fn kur() {
    if BASLADI.swap(true, Ordering::SeqCst) {
        return;
    }
    if let Err(e) = ctrlc::set_handler(|| iptal_et("GitLab işi durdurdu (sinyal)")) {
        say(format!("UYARI: sinyal yakalayıcı kurulamadı ({e}); iptalde testler kapanmayabilir"));
    }
    if env("ULAK_UST_SUREC_IZLE").as_deref() == Some("off") {
        return;
    }
    if let Some(ust) = UstSurec::simdiki() {
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(2));
            if !ust.yasiyor() {
                iptal_et("GitLab işi durdurdu (iş kabuğu kapandı)");
            }
        });
    }
}

/// İptal sürüyorsa ana akış burada durur: alt süreç kapanınca ana akış devam edip ("testler bitti")
/// divan'a bildirim gitmeden çıkmasın; süreci iptal iş parçası sonlandırır.
pub fn surerken_bekle() {
    while IPTAL_EDILIYOR.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Kayıtlı süreç ağaçlarını kapatır, divan'a bildirir, çıkar.
pub fn iptal_et(neden: &str) {
    if IPTAL_EDILIYOR.swap(true, Ordering::SeqCst) {
        return;
    }
    say(format!("İPTAL: {neden}; testler ve alt süreçler durduruluyor"));
    let pidler: Vec<u32> = COCUKLAR.lock().unwrap().clone();
    for pid in &pidler {
        agaci_sonlandir(*pid);
    }
    if let Some((server, token, run_id)) = KOSUM.lock().unwrap().clone() {
        let ok = crate::client::Client::with_timeout(&server, &token, Duration::from_secs(5))
            .post_json(
                &format!("/api/ci/runs/{run_id}/finish"),
                &serde_json::json!({ "status": "interrupted" }),
            )
            .is_ok_and(|r| r.status < 300);
        say(if ok {
            "koşum divan'da 'yarıda kesildi' olarak işaretlendi".to_string()
        } else {
            "divan'a ulaşılamadı; koşum zaman aşımıyla 'yarıda kesildi' olacak".to_string()
        });
    }
    std::process::exit(EXIT_IPTAL);
}

/// Sürecin ve bütün torunlarının kapatılması: önce nazikçe (SIGTERM), 3 sn sonra zorla.
pub fn agaci_sonlandir(pid: u32) {
    #[cfg(unix)]
    {
        let mut hepsi = torunlar(pid);
        hepsi.push(pid);
        sinyal_gonder(&hepsi, "-TERM");
        for _ in 0..30 {
            std::thread::sleep(Duration::from_millis(100));
            if hepsi.iter().all(|p| !std::path::Path::new(&format!("/proc/{p}")).exists()) {
                return;
            }
        }
        // bu arada doğan torunlar da
        let mut kalan = torunlar(pid);
        kalan.extend(hepsi);
        sinyal_gonder(&kalan, "-KILL");
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

#[cfg(unix)]
fn sinyal_gonder(pidler: &[u32], sinyal: &str) {
    if pidler.is_empty() {
        return;
    }
    let _ = std::process::Command::new("kill")
        .arg(sinyal)
        .args(pidler.iter().map(|p| p.to_string()))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// `/proc/<pid>/stat`'tan üst süreç: `pid (ad) durum ppid ...`; ad boşluk ve parantez içerebilir.
#[cfg(unix)]
pub fn stat_ppid(stat: &str) -> Option<u32> {
    let son = stat.rfind(')')?;
    stat[son + 1..].split_whitespace().nth(1)?.parse().ok()
}

/// Bir sürecin bütün torunları (Linux `/proc`; başka sistemlerde boş).
#[cfg(unix)]
pub fn torunlar(kok: u32) -> Vec<u32> {
    let mut ebeveyn: Vec<(u32, u32)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir("/proc") {
        for e in rd.flatten() {
            let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            if let Some(pp) = std::fs::read_to_string(e.path().join("stat")).ok().as_deref().and_then(stat_ppid) {
                ebeveyn.push((pid, pp));
            }
        }
    }
    let mut out = Vec::new();
    let mut sira = vec![kok];
    while let Some(p) = sira.pop() {
        for (c, _) in ebeveyn.iter().filter(|(_, pp)| *pp == p) {
            if !out.contains(c) {
                out.push(*c);
                sira.push(*c);
            }
        }
    }
    out
}

/// ulak'ı başlatan süreç (GitLab iş kabuğu).
struct UstSurec {
    #[cfg(unix)]
    pid: u32,
    #[cfg(windows)]
    handle: isize,
}

#[cfg(unix)]
impl UstSurec {
    fn simdiki() -> Option<Self> {
        let pid = std::os::unix::process::parent_id();
        (pid > 1).then_some(UstSurec { pid })
    }
    /// Üst süreç ölünce ulak başka bir sürece (init ya da alt-süreç biçici) bağlanır.
    fn yasiyor(&self) -> bool {
        std::os::unix::process::parent_id() == self.pid
    }
}

#[cfg(windows)]
impl UstSurec {
    fn simdiki() -> Option<Self> {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcessId, OpenProcess, PROCESS_SYNCHRONIZE};
        // SAFETY: Win32 süreç anlık görüntüsü; tutamaçlar kapatılır, yapı boyutu ayarlanır.
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE {
                return None;
            }
            let ben = GetCurrentProcessId();
            let mut e: PROCESSENTRY32W = std::mem::zeroed();
            e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut ust = None;
            let mut var = Process32FirstW(snap, &mut e) != 0;
            while var {
                if e.th32ProcessID == ben {
                    ust = Some(e.th32ParentProcessID);
                    break;
                }
                var = Process32NextW(snap, &mut e) != 0;
            }
            CloseHandle(snap);
            let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, ust?);
            (!h.is_null()).then_some(UstSurec { handle: h as isize })
        }
    }
    fn yasiyor(&self) -> bool {
        use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        // SAFETY: tutamaç simdiki()'de açıldı ve süreç boyunca açık kalır.
        unsafe { WaitForSingleObject(self.handle as _, 0) == WAIT_TIMEOUT }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn test_sw_1_8_stat_ppid() {
        assert_eq!(stat_ppid("1234 (java) S 77 1234 1234 0 -1"), Some(77));
        assert_eq!(stat_ppid("55 (a b) c) R 9 55 55"), Some(9), "adda boşluk ve parantez");
        assert_eq!(stat_ppid("bozuk"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_sw_1_8_agac_sonlandirilir() {
        let mut c = std::process::Command::new("sh")
            .args(["-c", "sleep 30 & sleep 30 & wait"])
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let t = torunlar(c.id());
        assert_eq!(t.len(), 2, "iki sleep torunu: {t:?}");
        agaci_sonlandir(c.id());
        let _ = c.wait();
        std::thread::sleep(Duration::from_millis(200));
        for p in t {
            let durum = std::fs::read_to_string(format!("/proc/{p}/stat")).unwrap_or_default();
            assert!(durum.is_empty() || durum.contains(") Z "), "torun {p} kapanmadı: {durum}");
        }
    }
}
