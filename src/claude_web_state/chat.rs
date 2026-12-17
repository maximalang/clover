use anthropic_wire::CreateMessageParams;
use serde_json::json;
use snafu::ResultExt;
use tracing::{Instrument, debug, info_span};
use wreq::{Method, Response, header::ACCEPT};

use super::ClaudeWebState;
use crate::{
    config::CLEWDR_CONFIG,
    error::{CheckClaudeErr, ClewdrError, WreqSnafu},
    utils::print_out_json,
};

impl ClaudeWebState {
    /// Admit one account per client turn. Only a later independent request
    /// can select a different account; never replay a refused submission.
    ///
    /// # Errors
    /// Returns the original admission, upstream or response error.
    pub async fn try_chat(
        &mut self,
        p: CreateMessageParams,
    ) -> Result<axum::response::Response, ClewdrError> {
        let model = p.model.clone();
        let mut state = self.to_owned();
        let cookie = state.request_cookie().await?;
        let result = async {
            state.bootstrap().await?;
            let r = state.send_chat(p).await?;
            state.transform_response(r).await
        }
        .instrument(info_span!("claude_web"))
        .await;
        crate::providers::shared::availability::observe_claude(
            "claude",
            &cookie,
            &model,
            &result,
            &state.cookie_pool,
        );
        result
    }

    /// Sends a message to the Claude API by creating a new conversation and processing the request
    ///
    /// This method performs several key operations:
    /// - Creates a new conversation with a unique UUID
    /// - Configures thinking mode if applicable
    /// - Transforms the client request to the Claude API format
    /// - Handles image uploads if present
    /// - Sends the request to the Claude API endpoint
    ///
    /// The method properly manages conversation state, including creating a new conversation,
    /// configuring its settings, and sending the actual message content. It handles special
    /// features like thinking mode for Pro accounts and image uploads for multimodal requests.
    ///
    /// # Arguments
    /// * `p` - The client request body containing messages and configuration
    ///
    /// # Returns
    /// * `Result<Response, ClewdrError>` - Response from Claude or error
    async fn send_chat(&mut self, p: CreateMessageParams) -> Result<Response, ClewdrError> {
        let org_uuid = self.org_uuid.clone().ok_or(ClewdrError::UnexpectedNone {
            msg: "Organization UUID is not set",
        })?;

        // Create a new conversation
        let new_uuid = uuid::Uuid::new_v4().to_string();
        let endpoint = self
            .endpoint
            .join(&format!("api/organizations/{org_uuid}/chat_conversations"))
            .map_err(|e| ClewdrError::Whatever {
                message: format!("Parse URL error: {e}"),
                source: Some(Box::new(e)),
            })?;
        let is_temporary = !CLEWDR_CONFIG.load().preserve_chats;
        let body = json!({
            "uuid": new_uuid,
            "name": if is_temporary { String::new() } else { format!("ClewdR-{}", chrono::Utc::now().format("%Y-%m-%d %H:%M:%S")) },
            "is_temporary": is_temporary,
        });

        let referer = if is_temporary {
            self.endpoint.join("new?incognito").map_or_else(
                |_| format!("{}new?incognito", crate::config::CLAUDE_ENDPOINT),
                |u| u.to_string(),
            )
        } else {
            self.endpoint.join("new").map_or_else(
                |_| format!("{}new", crate::config::CLAUDE_ENDPOINT),
                |u| u.to_string(),
            )
        };

        self.build_request(Method::POST, &endpoint)
            .header(wreq::header::REFERER, referer)
            .json(&body)
            .send()
            .await
            .context(WreqSnafu {
                msg: "Failed to create new conversation",
            })?
            .check_claude()
            .await?;
        self.conv_uuid = Some(new_uuid.clone());
        debug!("New conversation created: {}", new_uuid);

        // preserve original params for possible post-call token accounting
        self.last_params = Some(p.clone());
        let mut body = json!({});
        // enable thinking mode
        body["settings"]["paprika_mode"] = if p.thinking.is_some() && self.is_pro() {
            "extended".into()
        } else {
            json!(null)
        };

        let endpoint = self
            .endpoint
            .join(&format!(
                "api/organizations/{org_uuid}/chat_conversations/{new_uuid}"
            ))
            .map_err(|e| ClewdrError::Whatever {
                message: format!("Parse URL error: {e}"),
                source: Some(Box::new(e)),
            })?;
        self.build_request(Method::PUT, &endpoint)
            .json(&body)
            .send()
            .await
            .context(WreqSnafu {
                msg: "Failed to configure conversation",
            })?
            .check_claude()
            .await?;
        // generate the request body
        // check if the request is empty
        let mut body = self.transform_request(p).ok_or(ClewdrError::BadRequest {
            msg: "Request body is empty",
        })?;

        // check images
        let images = std::mem::take(&mut body.images);

        // upload images
        let files = self.upload_images(images).await;
        body.files = files;

        // send the request
        print_out_json(&body, "claude_web_clewdr_req.json");
        let endpoint = self
            .endpoint
            .join(&format!(
                "api/organizations/{org_uuid}/chat_conversations/{new_uuid}/completion"
            ))
            .expect("Url parse error");

        self.build_request(Method::POST, &endpoint)
            .json(&body)
            .header(ACCEPT, "text/event-stream")
            .send()
            .await
            .context(WreqSnafu {
                msg: "Failed to send chat request",
            })?
            .check_claude()
            .await
    }
}
