use crate::EngineState;
use axum::Router;
use std::sync::Arc;

pub(crate) fn router() -> Router<Arc<EngineState>> {
    Router::new()
}
