# ulak/src/iptal.rs

**Amaç:** SW-1.8 — GitLab işi iptal edilince (ya da zaman aşımına uğrayınca) ulak'ın ve başlattığı
süreçlerin (Maven, test JVM'i, Xvfb, kod ajanı, `ulak watch`) kapanması.

GitLab runner iptalde çoğu zaman yalnızca işin kabuğunu (bash / PowerShell) öldürür; ulak ve
altındaki süreçler sahipsiz kalıp koşmaya devam ediyordu (yeniden üretildi: kabuğa SIGTERM ya da
SIGKILL → ulak ve `sleep` sürüyor; süreç grubuna SIGTERM → hepsi kapanıyor).

## Kurulum — `kur()` (main, her alt komutta bir kez)
- Sinyal: `ctrlc` (`termination`): Unix'te SIGINT, SIGTERM, SIGHUP; Windows'ta Ctrl-C, Ctrl-Break,
  pencere kapanması.
- Üst süreç bekçisi: 2 sn'de bir. Unix: `parent_id()` başlangıçtaki üst süreçten farklıysa (ulak
  init'e ya da alt-süreç biçiciye bağlandı) iş kabuğu kapanmış demektir. Windows: üst süreç
  (ToolHelp anlık görüntüsünden) `OpenProcess(SYNCHRONIZE)` ile açılır, `WaitForSingleObject(…, 0)`
  sonlandığını gösterirse. `ULAK_UST_SUREC_IZLE=off` bekçiyi kapatır (ulak bilerek arka planda
  koşturuluyorsa).

## Kayıt
- `kaydet(pid)` / `birak(pid)`: iptalde kapatılacak çocuklar. Kaydedenler: test komutu
  (`runner::run_streaming`, fix doğrulama koşusu dahil), izleyici (`spawn_watcher`), kod ajanı
  (`fix::run_with_timeout`, `ulak degerlendir` de bunu kullanır).
- `kosum(sunucu, token, run_id)`: koşum açıldıktan sonra (`runner::start`).

## İptal — `iptal_et(neden)` (bir kez)
1. `İPTAL: <neden>; testler ve alt süreçler durduruluyor` satırı.
2. Her kayıtlı süreç için `agaci_sonlandir`: Unix'te `/proc` üzerinden bütün torunlar bulunur
   (`stat_ppid`: `pid (ad) durum ppid …`, ad boşluk/parantez içerebilir), hepsine SIGTERM, 3 sn içinde
   kapanmayanlara (ve bu arada doğanlara) SIGKILL. Windows'ta `taskkill /T /F /PID`.
3. Koşum açıksa `POST /api/ci/runs/{id}/finish {"status":"interrupted"}` (5 sn zaman aşımı); başarılı
   değilse divan'ın takılma denetimi koşumu zaten "yarıda kesildi" yapar.
4. Çıkış kodu **130**.

`surerken_bekle()`: alt süreç kapanınca ana akış devam edip ("testler bitti") divan'a bildirim
gitmeden çıkmasın diye `run_streaming` / ajan beklemesi / `main` sonunda çağrılır; iptal sürüyorsa
süreci iptal iş parçası sonlandırır.

Alt süreçler ayrı süreç grubunda başlatılmaz: runner işi süreç grubuyla öldürürse hepsi yine kapanır.

## Testler
`test_sw_1_8_stat_ppid`, `test_sw_1_8_agac_sonlandirilir` (Linux); rehearse SW-1.8 (Unix): iş kabuğu
SIGKILL ile öldürülür, sahte test ve ulak kapanır, koşum `interrupted`.

## Python karşılığı
`signal.signal(SIGTERM/SIGINT/SIGHUP, …)`, `os.getppid()` bekçisi (Windows: `psutil.Process().parent()`
ve `is_running()`), ağaç için `psutil.Process(pid).children(recursive=True)`.
