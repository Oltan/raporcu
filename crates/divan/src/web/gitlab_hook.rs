//! POST /api/gitlab/webhook — X-Gitlab-Token ile doğrulanır (SW-9.3).

use crate::AppState;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use subtle::ConstantTimeEq;

pub async fn webhook(State(st): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let given = headers.get("x-gitlab-token").and_then(|v| v.to_str().ok()).unwrap_or("");
    let ok = st
        .cfg
        .gitlab_webhook_token
        .as_ref()
        .is_some_and(|t| t.expose().len() == given.len() && bool::from(t.expose().as_bytes().ct_eq(given.as_bytes())));
    if !ok {
        tracing::warn!("webhook reddedildi: X-Gitlab-Token yanlış");
        return (StatusCode::UNAUTHORIZED, "X-Gitlab-Token yanlış").into_response();
    }
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return (StatusCode::BAD_REQUEST, "json değil").into_response();
    };
    let kind = v["object_kind"].as_str().unwrap_or("").to_string();
    let st2 = st.clone();
    let res = st
        .db
        .write(move |c| {
            // (kapatılan koşumlar, kendiliğinden başlatılacak fix, ona aktarılacak değişkenler)
            let mut sonra: (Vec<i64>, Option<(i64, String, String)>, Vec<(String, String)>) = (vec![], None, vec![]);
            match kind.as_str() {
                "pipeline" => {
                    if let Some((pid, pipeline, status, source)) = crate::gitlab::apply_pipeline_event(c, &v)? {
                        // SW-5.3: gece (schedule) pipeline'ı bitince özet e-posta
                        let done = matches!(status.as_str(), "success" | "failed");
                        if done && source.as_deref() == Some("schedule") {
                            if let Err(e) = crate::email::send_for_pipeline(&st2, c, pid, &pipeline) {
                                tracing::warn!(hata = %e, "özet e-posta gönderilemedi");
                            }
                        }
                        // SW-3.5: test işi yarıda kaldıysa (iptal, çökme) report işi koşmamıştır;
                        // koşum burada kapatılır, fix işi de koşmadıysa kendiliğinden başlatılır
                        if crate::gitlab::pipeline_bitti_mi(&status) {
                            sonra.0 = crate::gitlab::yarida_kalanlari_kapat(c, pid, &pipeline)?;
                            // pipeline'ın kendi değişkenleri: gündüz schedule'ı ULAK_FIX=off ise fix başlatılmaz
                            let degiskenler = crate::gitlab::pipeline_degiskenleri(&v);
                            if crate::gitlab::fix_kapali_miydi(&degiskenler) {
                                tracing::info!(pipeline_id = %pipeline, "pipeline'da ULAK_FIX=off: yarıda kalsa da fix başlatılmaz");
                            } else if st2.cfg.yarida_kalinca_fix
                                && st2.cfg.gitlab_url.is_some()
                                && !crate::gitlab::fix_isi_kostu_mu(&v["builds"])
                            {
                                sonra.1 = crate::gitlab::otomatik_fix_adayi(c, pid, &pipeline)?;
                                sonra.2 = crate::gitlab::aktarilacak_degiskenler(&degiskenler);
                            }
                        }
                    }
                }
                "merge_request" => {
                    crate::gitlab::apply_mr_event(c, &v)?;
                }
                _ => {}
            }
            Ok(sonra)
        })
        .await;
    let res = match res {
        Ok((kapanan, fix, ek)) => {
            for id in kapanan {
                crate::hooks::after_finish(&st, id).await;
            }
            if let Some((run_id, proje, branch)) = fix {
                let st3 = st.clone();
                tokio::task::spawn_blocking(move || {
                    match crate::gitlab::trigger_fix_pipeline_with(&st3, &proje, &branch, run_id, None, &ek) {
                        Ok(_) => tracing::info!(
                            run_id,
                            "test işi yarıda kaldı, fix işi koşmadı: fix pipeline'ı kendiliğinden başlatıldı"
                        ),
                        Err(e) => tracing::warn!(run_id, hata = %e, "fix pipeline'ı kendiliğinden başlatılamadı"),
                    }
                });
            }
            Ok(())
        }
        Err(e) => Err(e),
    };
    match res {
        Ok(()) => (StatusCode::OK, "ok").into_response(),
        Err(e) => crate::web::AppError::from(e).into_response(),
    }
}
