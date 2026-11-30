# ulak/src/upload.rs

**Amaç:** `ulak upload` (SW-2.1, 2.6, 5.4) ve `ulak finish` (SW-3.5).

## upload
0. (0.2.6) `.ulak/kapandi` varsa (koşum test işinde `ulak start` tarafından gönderilip bitirildi):
   kuyruk varsa `--resume` gibi gönderir, yoksa "yapılacak bir şey yok", çıkış 0.
   Yerelde ne `*-result.json` ne kuyruk varsa (test işinin artifact'ı gelmedi ya da test işi koşumu
   bitiremeden düştü) 422 almak yerine `artifact_yok`: `GET /api/ci/runs/pipeline/<CI_PIPELINE_ID>
   ?project_path=&project_id=` ile koşum bulunur, `run.json` yazılır; koşum `running` ise
   `finish interrupted` ("test işi yarıda kalmış"), değilse "zaten bitmiş"; ikisinde de
   `.ulak/kapandi`, çıkış 0. Bulunamazsa (404) "test işinden sonuç gelmedi …", çıkış 1.
1. `run.json` varsa run_id ile çıktı. Sonuç klasörü yoksa UYARI.
2. `zip_results`: klasördeki dosyalar ada göre sıralı `allure-results/<ad>` olarak; `.json`/`.txt`
   deflate, diğerleri (görüntü, video) stored. `.ulak/sonuclar-<uuid>.zip`.
3. Hedef: `run.json` varsa `POST /api/ci/runs/<id>/upload` (canlı koşumun son toplu zip'i,
   tekrarlar sayılmaz), yoksa `POST /api/ci/runs?<CiInfo sorgusu>` (yeni koşum).
4. Yeniden denemeli gönderim.
   - 2xx: zip silinir; `run.json` + `ulak.env` (`ULAK_REPORT_URL`) yazılır; "yüklendi: N sonuç
     (M tekrar), K ek" ve **"Rapor: <url>"** (pipeline environment linki ve iş çıktısı, SW-5.4).
   - 4xx: sunucu mesajı (`hata` alanı), çıkış 1.
   - Ağ hatası: zip `.ulak/queue/<uuid>.zip` + `<uuid>.json` (`{path, zip, run_id}`), "Sonuçlar …
     saklandı (GitLab artifact). Sunucu geri gelince: ulak upload --resume", çıkış 1.

## upload --resume [--queue klasör]
Kuyruktaki her `.json` (ada göre sıralı) için kaydedilen hedefe zip gönderilir; başarıda iki dosya
silinir. Kuyruk boşsa "gönderilecek sonuç yok". Birisi başarısızsa çıkış 1.

## finish [--status]
`.ulak/kapandi` varsa atlanır ("koşum zaten bitirildi", 0). `run.json` yoksa atlanır (0). `POST /api/ci/runs/<id>/finish`; başarıda "koşum finished: N
senaryo, X geçti, Y kaldı. Rapor: …"; hata UYARI + çıkış 1 (sunucu zaman aşımıyla kapatır).

## Testler
`test_sw_2_1_zip_results_contains_all_files`; prova SW-2.6, 5.4, 3.5.

## Python karşılığı
`zipfile.ZipFile(…, compression=ZIP_DEFLATED)`; görüntü/video için `zf.write(…, compress_type=ZIP_STORED)`; akış halinde gönderim `requests.post(data=open(zip, "rb"))`.
