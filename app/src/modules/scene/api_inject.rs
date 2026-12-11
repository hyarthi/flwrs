//! REST for injects: an event sent into a running scene as if a node emitted
//! it (`crate::modules::inject`).

use crate::modules::api_error::{ApiError, ErrorBody};
use crate::modules::director::inject::{InjectReport, InjectWhat};
use crate::modules::inject::{Make, check_make};
use crate::modules::scene::api::Svc;
use crate::modules::scene::service::ServiceError;
use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::Value;
use utoipa::ToSchema;

/// What to send: exactly one of the three.
#[derive(Deserialize, ToSchema, Debug)]
#[serde(deny_unknown_fields)]
pub(crate) struct InjectRequest {
    /// Set values: the payload as JSON, shaped by the node's out schema.
    #[serde(default)]
    #[schema(value_type = Option<Object>)]
    pub payload: Option<Value>,
    /// A Lua script, the body of `function(ctx)`, returning the payload.
    /// `ctx`: `scene_id`, `node_id`, `preset` (nil here), `count` (one-off
    /// sends so far), `time` (Unix ms).
    #[serde(default)]
    pub lua: Option<String>,
    /// One of the node's saved presets (`config.inject`), as the running
    /// scene has it.
    #[serde(default)]
    pub preset: Option<String>,
}

impl InjectRequest {
    fn what(self) -> Result<InjectWhat, ServiceError> {
        match (self.preset, self.payload, self.lua) {
            (Some(name), None, None) => Ok(InjectWhat::Preset(name)),
            (None, payload, lua) => {
                let errors = check_make("request", payload.as_ref(), lua.as_deref());
                if !errors.is_empty() {
                    return Err(ServiceError::Invalid(errors));
                }
                Ok(InjectWhat::Make(match (payload, lua) {
                    (Some(p), _) => Make::Values(p),
                    (_, Some(l)) => Make::Lua(l),
                    _ => unreachable!("checked above"),
                }))
            }
            _ => Err(ServiceError::Invalid(vec![
                "request: give one of preset, payload (set values) or lua (a script)".into(),
            ])),
        }
    }
}

#[utoipa::path(
    post,
    path = "/by-id/{id}/nodes/by-id/{node_id}/inject",
    operation_id = "node-inject",
    summary = "Send an event into the running scene as if the node emitted it",
    description = "The event is made from set values (`payload`, shaped by the node's out schema), a Lua script (`lua`: the body of `function(ctx)`, returning the payload; the mapping sandbox and its default limits) or one of the node's saved presets (`preset`). Then it's mapped and routed down the node's out-edges like the node's own events: a new trace, starting at the node. Sources and transforms only. The answer says how routing went, edge by edge; a full target queue that blocks makes it wait like the node's own events. The plugin never sees it. 409 when the scene isn't running, or runs a graph without the node.",
    params(
        ("id" = String, Path, description = "Scene ID"),
        ("node_id" = String, Path, description = "Node ID"),
    ),
    request_body = InjectRequest,
    responses(
        (status = 200, description = "Routed", body = InjectReport),
        (status = 404, description = "No such scene, node or preset", body = ErrorBody),
        (status = 409, description = "The scene isn't running, or doesn't run the node", body = ErrorBody),
        (status = 422, description = "A sink, a bad request, or a payload that couldn't be made", body = ErrorBody),
        (status = 503, description = "The director isn't answering", body = ErrorBody),
    )
)]
pub(super) async fn inject_node_event(
    State(service): State<Svc>,
    Path((id, node_id)): Path<(String, String)>,
    Json(request): Json<InjectRequest>,
) -> Result<Json<InjectReport>, ApiError> {
    let what = request.what()?;
    Ok(Json(service.inject(&id, &node_id, what).await?))
}

pub(super) fn routes() -> Router<Svc> {
    Router::new().route(
        "/scenes/by-id/{id}/nodes/by-id/{node_id}/inject",
        post(inject_node_event),
    )
}

#[cfg(test)]
mod tests {
    use crate::modules::director::handle::DirectorCommand;
    use crate::modules::director::inject::{InjectError, InjectReport, InjectWhat};
    use crate::modules::inject::Make;
    use crate::modules::scene::api::Api;
    use crate::modules::scene::service::tests::fixture;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    async fn post(service: super::Svc, uri: &str, body: Value) -> (StatusCode, Value) {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = Api::build_router(service).oneshot(req).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn inject_over_http() {
        let f = fixture().await;
        let scene = f.scene().await;
        let node = f.node(&scene.id, "test-source", Value::Null).await;
        let uri = format!("/scenes/by-id/{}/nodes/by-id/{}/inject", scene.id, node.id);

        // The director answers (here: a stand-in).
        let director = &f.director;
        let answer = |result: Result<InjectReport, InjectError>, expect: InjectWhat| async move {
            let mut rx = director.lock().await;
            match rx.recv().await {
                Some(DirectorCommand::Inject { what, reply, .. }) => {
                    assert_eq!(what, expect);
                    let _ = reply.send(result);
                }
                other => panic!("expected Inject, got {other:?}"),
            }
        };
        let report = InjectReport {
            payload: json!({"x": 1}),
            targets: 2,
            queued: 1,
            filtered: 1,
            ..Default::default()
        };
        let ((code, body), ()) = tokio::join!(
            post(f.service, &uri, json!({"payload": {"x": 1}})),
            answer(Ok(report), InjectWhat::Make(Make::Values(json!({"x": 1}))))
        );
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(
            (body["targets"].clone(), body["filtered"].clone()),
            (json!(2), json!(1))
        );

        let ((code, body), ()) = tokio::join!(
            post(f.service, &uri, json!({"preset": "hot"})),
            answer(
                Err(InjectError::NotRunning),
                InjectWhat::Preset("hot".into())
            )
        );
        assert_eq!(code, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "the scene isn't running");

        let ((code, _), ()) = tokio::join!(
            post(f.service, &uri, json!({"preset": "nope"})),
            answer(
                Err(InjectError::UnknownPreset(node.id.clone(), "nope".into())),
                InjectWhat::Preset("nope".into())
            )
        );
        assert_eq!(code, StatusCode::NOT_FOUND);

        // Checked before the director is asked.
        for bad in [
            json!({}),
            json!({"payload": {}, "lua": "return {}"}),
            json!({"preset": "a", "payload": {}}),
            json!({"payload": [1]}),
        ] {
            let (code, body) = post(f.service, &uri, bad.clone()).await;
            assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
        }
        let (code, _) = post(f.service, &uri, json!({"payload": {}, "x": 1})).await;
        assert!(code.is_client_error());
        let (code, _) = post(
            f.service,
            &format!("/scenes/by-id/{}/nodes/by-id/nope/inject", scene.id),
            json!({"payload": {}}),
        )
        .await;
        assert_eq!(code, StatusCode::NOT_FOUND);
        assert!(f.commands().await.is_empty());
    }
}
