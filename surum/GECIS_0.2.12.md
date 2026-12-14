# 0.2.11 → 0.2.12

Sıralı koşuda (`ULAK_SIRA=on`) tekrar deneme artık varsayılan olarak **test projesinin kendi**
anında-tekrar mekanizmasına bırakılır (ör. `-Dretry.count` okuyan metot). `SiraliKosucu`'nun kendi
tekrarı varsayılan kapalı (`ULAK_SIRA_TEKRAR`, 0; 0.2.11'de 1'di). İkisi birden çalışınca bir senaryo
iki kat tekrar koşuyordu.

Sözleşme, veritabanı, `.env` ve destek jar'ı (1.2.0) aynı.

## Yapılacak
- Sunucuda `divan` ve `tools` altındaki `ulak-linux`, `ulak-windows.exe`'yi değiştirin.
- `-Dretry.count`'u bugünkü gibi verin (pom, `ULAK_EXTRA_ARGS` ya da `ULAK_TEST_COMMAND`); ulak ona dokunmaz.
- Kendi tekrar metodunuz yoksa `ULAK_SIRA_TEKRAR: "1"` verin.

## Kontrol
- Test logunda `[divan] parça k: kalanlar yeniden koşuyor` satırı çıkmamalı (SiraliKosucu tekrarı kapalı);
  tekrar kendi metodunuzun logunda görünür.
