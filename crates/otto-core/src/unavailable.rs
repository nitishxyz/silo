//! The model of a session whose own can't be resolved now (withdrawn from the plan, signed out): the session still
//! opens, shows its history and can switch model; a turn looks the model up again and fails with the reason.
use crate::{Error, ModelResolver};
use otto_llm::{CallCx, Caps, ErrorClass, EventStream, LlmError, Model, ModelInfo, Request};
use std::sync::Arc;

struct Unavailable {
    info: ModelInfo,
    models: Arc<dyn ModelResolver>,
}

pub(crate) fn model(models: &Arc<dyn ModelResolver>, row: &otto_store::Session) -> Arc<dyn Model> {
    let caps = Caps { context_window: row.meta["context"]["window"].as_u64().unwrap_or_default(), ..Caps::default() };
    let info =
        ModelInfo { id: row.model.clone(), provider: row.provider.as_str().into(), name: row.model.clone(), caps, pricing: None, list_pricing: None };
    Arc::new(Unavailable { info, models: models.clone() })
}

impl Unavailable {
    fn resolve(&self) -> Result<Arc<dyn Model>, LlmError> {
        self.models.resolve(self.info.provider.as_str(), &self.info.id).map_err(|error| match error {
            Error::Model(error) => error,
            error => LlmError::new(ErrorClass::InvalidRequest, error.to_string()),
        })
    }
}

#[async_trait::async_trait]
impl Model for Unavailable {
    fn info(&self) -> &ModelInfo {
        &self.info
    }
    async fn stream(&self, request: Request, cx: CallCx) -> Result<EventStream, LlmError> {
        self.resolve()?.stream(request, cx).await
    }
    async fn prepare_auth(&self) -> Result<(), LlmError> {
        self.resolve()?.prepare_auth().await
    }
}
