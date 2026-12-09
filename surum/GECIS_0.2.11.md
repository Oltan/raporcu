# 0.2.10 → 0.2.11

Yeni: senaryolar `ULAK_TAGS` sırasıyla, **tek JVM'de** koşabilir (SW-3.7). Uygulama bir kez açılır,
parçalar arasında kapanmaz. Varsayılan kapalı; açmazsanız hiçbir şey değişmez.
Sözleşme, veritabanı ve `.env` aynı.

## Sunucu
- `divan` ve `tools` klasöründeki iki ulak dosyasını (`ulak-linux`, `ulak-windows.exe`) değiştirin,
  divan'ı yeniden başlatın.

## Sıralı koşuyu kullanmak için (test projesi)
1. Destek jar'ını 1.2.0'a yükseltin (`surum/java/README.md`), ya da kaynak kopyalıyorsanız
   `SiraliKosucu.java`'yı kopyalayın.
2. `src/test/java/<paketiniz>/SiraliKosucuTest.java`:
   ```java
   public class SiraliKosucuTest extends divan.destek.SiraliKosucu {}
   ```
3. `.gitlab-ci.yml` `variables:` altına `ULAK_SIRA: "on"` (ya da Run pipeline / schedule değişkeni).
4. `ULAK_TAGS`'i sırayla yazın: `@giris or @kullanici or @rapor`. Boşsa `features.txt` satır sırası.

## İsteğe bağlı değişkenler
- `ULAK_SIRA_TEKRAR` (1): kalan senaryo, kendi parçasının hemen ardından kaç kez yeniden denensin.
  Surefire'ın `rerun.count`'u sıralı koşuda kapatılır (yoksa bütün sıra baştan koşardı).
- `ULAK_SIRA_SINIF` (`SiraliKosucuTest`): sınıfa başka ad verdiyseniz.

## Kontrol
- `ulak preflight` → "Sıralı koşucu (SiraliKosucu) ekli". Yoksa uyarı verir.
- Test işinin logunda: `sıralı koşu (tek JVM, ULAK_SIRA): 1) @giris  2) @kullanici …` ve her parça
  başında `[divan] sıralı koşu 1/3: …`.
- Maven çıktısında `Tests run: 1 … in …SiraliKosucuTest` (tek test, tek JVM).
