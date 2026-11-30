# divan/src/web/gitlab_hook.rs

**Amaç:** `POST /api/gitlab/webhook` (SW-3.6, 9.3, 5.3, 7.5).

1. `X-Gitlab-Token` başlığı `GITLAB_WEBHOOK_TOKEN` ile sabit zamanlı karşılaştırılır; ayarlı değil
   ya da yanlışsa **401** + WARN.
2. Gövde JSON değilse 400.
3. `object_kind`:
   - `pipeline` → `gitlab::apply_pipeline_event`; durum `success|failed` ve kaynak `schedule` ise
     `email::send_for_pipeline` (hata e-postayı düşürür, webhook'u değil).
     (0.2.8) Durum bitti sayılıyorsa (`success|failed|canceled|skipped`): o pipeline'ın hâlâ
     `running` koşumları `gitlab::yarida_kalanlari_kapat` ile `interrupted` (test işi yarıda kaldı,
     report işi koşmadı; ardından `after_finish`: canlı ekran temizlenir, triage, Jira).
     (0.2.9) Pipeline'ın kendi değişkenleri (`object_attributes.variables`: Run pipeline formu,
     schedule, API) okunur: `ULAK_FIX=off` ve `ULAK_DEGERLENDIR` `on` değilse fix başlatılmaz (gündüz
     schedule'ı). Başlatılırsa `ULAK_*` ve `UYGULAMA_*` değişkenleri fix pipeline'ına aktarılır.
     `YARIDA_KALINCA_FIX` açık, `GITLAB_URL` ayarlı ve olayın `builds` listesinde `fix` aşamasında
     koşmuş iş yoksa (`gitlab::fix_isi_kostu_mu`) `gitlab::otomatik_fix_adayi` (yarıda kesilmiş, kalan
     senaryosu olan, auto-fix branch'i olmayan, daha önce başlatılmamış koşum; `runs.otomatik_fix_at`
     işaretlenir) için `trigger_fix_pipeline` arka planda çağrılır (`ULAK_FIX_ONLY=true`,
     `ULAK_RUN_ID`). Log: `fix pipeline'ı kendiliğinden başlatıldı`.
   - `merge_request` → `gitlab::apply_mr_event`.
   - diğer → yok sayılır.
4. 200 "ok".

GitLab ayarı: proje → Webhooks, Pipeline events + Merge request events.
