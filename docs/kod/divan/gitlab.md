# divan/src/gitlab.rs

**Amaç:** GitLab webhook olaylarını işleme (SW-3.6, 7.5) ve fix pipeline'ı tetikleme (SW-7.4).

- `apply_pipeline_event(c, json)`: `object_attributes.id/status/ref/source/url`, `project.id/
  path_with_namespace/web_url`. Proje yoksa oluşturulur. `pipelines` tablosuna
  `(proje, pipeline_id)` tekil upsert. Log: `webhook alındı`. Döner: (proje, pipeline, durum, kaynak).
- `apply_mr_event(c, json)`: `object_attributes.iid/state` → `merged`/`closed`/`opened`; aynı
  projedeki `fix_attempts.mr_iid` satırlarının `mr_state`'ini günceller (self-healing panelinde
  birleştirilen/reddedilen).
- `trigger_fix_pipeline(st, proje, ref, koşum)`: `POST <GITLAB_URL>/api/v4/projects/<id>/pipeline`,
  başlık `PRIVATE-TOKEN`, gövde `{ref, variables:[ULAK_FIX_ONLY=true, ULAK_RUN_ID=<koşum>]}`. CI
  şablonunda bu değişkenle yalnızca fix işi koşar. Hata metinleri gizli değerlerden temizlenir
  (SW-9.2), WARN log.
- `agent()`: HTTP istemcisi (Jira da kullanır), 30 sn zaman aşımı, sistem proxy'si + NO_PROXY.
  Sertifikalar `CA_ENV = DIVAN_CA_DOSYASI` ya da sistem deposu (`common/tls.md`); CA dosyası okunamazsa
  hata loglanıp sistem deposuna düşülür. Bağlantı hatası sertifikadansa mesaja `tls::hint` eklenir.

## Testler
`tests/entegrasyon.rs`: 3.6, 7.4, 7.5, 9.2.


Not: `trigger_fix_pipeline(st, proje, ref, koşum, senaryo?)` — senaryo verilirse değişkenlere `ULAK_FIX_SCENARIO_ID` eklenir (senaryo sayfasındaki düğme).

## Yarıda kalan test (SW-3.5, 0.2.8)
- `pipeline_bitti_mi(durum)`: `success|failed|canceled|skipped`.
- `yarida_kalanlari_kapat(c, proje, pipeline)`: pipeline'ın `running` koşumları yeniden sayılıp
  `interrupted`; WARN log.
- `fix_isi_kostu_mu(builds)`: webhook `builds` içinde `stage = fix` ve durumu
  `success|failed|running|pending` olan iş var mı.
- `otomatik_fix_adayi(c, proje, pipeline)`: `interrupted`, `failed+broken > 0`, branch `auto-fix/`
  değil, `otomatik_fix_at` boş olan son koşum; bulunursa `otomatik_fix_at` yazılır (bir kez).
- (0.2.9) `pipeline_degiskenleri(olay)`: `object_attributes.variables` (anahtar, değer).
  `fix_kapali_miydi`: `ULAK_FIX=off` ve `ULAK_DEGERLENDIR != on`. `aktarilacak_degiskenler`: `ULAK_*`,
  `UYGULAMA_*` (`ULAK_FIX_ONLY`, `ULAK_RUN_ID`, `ULAK_FIX_SCENARIO_ID` hariç).
  `trigger_fix_pipeline_with(…, ek)`: ek değişkenlerle fix pipeline'ı.
