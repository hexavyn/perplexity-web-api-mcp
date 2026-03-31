use crate::combine::combine_answer_and_web_results;
use futures_util::TryStreamExt;
use perplexity_web_api::{
    Client, FollowUpContext, ModelPreference, ReasonModel, SearchEvent, SearchMode,
    SearchModel, SearchRequest, Source,
};
use rmcp::{
    handler::server::{
        router::tool::ToolRouter,
        wrapper::{Json, Parameters},
    }, model::{Implementation, ProgressNotificationParam, ServerCapabilities, ServerInfo}, schemars,
    service::RequestContext,
    tool,
    tool_handler,
    tool_router,
    ErrorData as McpError, RoleServer, ServerHandler,
};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::time::Duration;
use tokio::time;
use tokio_stream::wrappers::IntervalStream;
use tokio_stream::StreamExt;
use tracing::debug;

// ---------------------------------------------------------------------------
// Request / Response schemas
// ---------------------------------------------------------------------------

/// Request payload for the web research tool.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PerplexityRequest {
    /// The research task spec.
    ///
    /// Use a concise Markdown spec: start with an H1 title, add a few context sections, and
    /// end with success criteria.
    pub query: String,

    /// Controls research depth.
    ///
    /// `false`: fast retrieval — use for lookups where a rough answer is acceptable. Accuracy
    /// is best-effort.
    ///
    /// `true`: thorough, multi-source reasoning — use for tasks that benefit from accuracy,
    /// synthesis, or depth. Slower but significantly higher quality.
    pub reasoning: bool,

    /// Source types to search. Omit for the default (`["web"]`).
    ///
    /// Supported values: `"web"`, `"scholar"`, `"social"`.
    #[serde(default)]
    pub sources: Option<Vec<String>>,

    /// Research context identifier from an earlier response.
    ///
    /// If available, prefer the latest `follow_up_uuid` returned by the tool so the request
    /// continues in the same context.
    ///
    /// Pass an empty string `""` only to intentionally start a fresh, isolated context
    /// instead of reusing prior context.
    pub follow_up_uuid: String,
}

/// Response payload returned by the web research tool.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PerplexityResponse {
    /// Cited Markdown answer with inline footnote references and source definitions.
    pub answer: String,

    /// Opaque context identifier for later requests.
    ///
    /// Retain this value and pass it back as `follow_up_uuid` when you want to continue the
    /// same research context.
    ///
    /// Maybe an empty string `""`, which means no reusable context was provided.
    pub follow_up_uuid: String,
}

// ---------------------------------------------------------------------------
// Server implementation
// ---------------------------------------------------------------------------

/// MCP server wrapping Perplexity AI client.
#[derive(Clone)]
pub struct PerplexityServer {
    client: Client,
    ask_model: Option<SearchModel>,
    reason_model: Option<ReasonModel>,
    tool_router: ToolRouter<Self>,
    incognito: bool,
}

impl PerplexityServer {
    /// Creates a new server instance with the given Perplexity client.
    pub fn new(
        client: Client,
        ask_model: Option<SearchModel>,
        reason_model: Option<ReasonModel>,
        incognito: bool,
    ) -> Self {
        let tool_router = Self::tool_router();
        Self { client, ask_model, reason_model, tool_router, incognito }
    }

    /// Helper to execute a search with the given mode.
    async fn do_search<F, Fut>(
        &self,
        params: PerplexityRequest,
        mode: SearchMode,
        model: Option<ModelPreference>,
        notify: &F,
    ) -> Result<PerplexityResponse, McpError>
    where
        F: (Fn(usize, String) -> Fut) + Send + Sync,
        Fut: Future<Output = ()> + Send,
    {
        let effective_mode =
            if mode == SearchMode::Auto && model.is_some() { SearchMode::Pro } else { mode };

        let mut request = SearchRequest::new(&params.query)
            .mode(effective_mode)
            .language("en-US")
            .incognito(self.incognito);

        if let Some(model) = model {
            request = request.model(model);
        }

        if let Some(sources) = params.sources
            && !sources.is_empty()
        {
            let srcs: Vec<Source> =
                sources.iter().filter_map(|s| s.parse::<Source>().ok()).collect();
            if !srcs.is_empty() {
                request = request.sources(srcs);
            }
        }

        if !params.follow_up_uuid.is_empty() {
            request = request.follow_up(FollowUpContext {
                backend_uuid: Some(params.follow_up_uuid),
                attachments: vec![],
            });
        }

        enum Progress {
            Event(SearchEvent),
            Tick,
            End,
        }

        let mut interval = time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);

        let (last, count, _) = self
            .client
            .search_stream(request)
            .await
            .map_err(|e| McpError::internal_error(format!("Perplexity API error: {e}"), None))?
            .map(|item| {
                item.map_err(|error| {
                    McpError::internal_error(
                        format!("Perplexity API stream error: {error}"),
                        None,
                    )
                })
                .map(Progress::Event)
            })
            // Force a final window flush before signaling stream end.
            .chain(tokio_stream::iter([
                Ok::<Progress, McpError>(Progress::Tick),
                Ok::<Progress, McpError>(Progress::End),
            ]))
            .merge(
                IntervalStream::new(interval)
                    .skip(1)
                    .map(|_| Ok::<Progress, McpError>(Progress::Tick)),
            )
            .map_while(|item| match item {
                Ok(Progress::End) => None,
                _ => Some(item),
            })
            .try_fold((None, 0usize, 0usize), |(last, total, count), event| async move {
                match event {
                    Progress::Event(event) => Ok((Some(event), total + 1, count + 1)),
                    Progress::Tick => {
                        if count > 0 {
                            notify(total, format!("Received {} event(s).", count)).await;
                        }
                        Ok((last, total, 0))
                    }
                    Progress::End => Ok((last, total, count)),
                }
            })
            .await?;

        let last = last.ok_or_else(|| {
            McpError::internal_error("Perplexity API returned no events", None)
        })?;
        let total = count + 1;
        notify(count, format!("Totally received {} event(s).", count)).await;

        let markdown =
            combine_answer_and_web_results(last.answer.as_deref(), &last.web_results)
                .ok_or_else(|| {
                    McpError::internal_error("Perplexity API returned no answer", None)
                })?;

        notify(total, "Web research complete.".to_string()).await;

        Ok(PerplexityResponse {
            answer: markdown,
            follow_up_uuid: last.backend_uuid.unwrap_or_default(),
        })
    }
}

// ---------------------------------------------------------------------------
// Tool definition
// ---------------------------------------------------------------------------

#[tool_router]
impl PerplexityServer {
    #[tool(
        name = "perplexity_ask",
        description = "Search the public web and return a cited Markdown answer. Supports \
                       multi-turn follow-ups via the returned follow_up_uuid.",
        annotations(
            title = "Web Research",
            read_only_hint = true,
            open_world_hint = true,
            destructive_hint = false,
            idempotent_hint = false,
        )
    )]
    pub async fn perplexity_ask(
        &self,
        Parameters(params): Parameters<PerplexityRequest>,
        context: RequestContext<RoleServer>,
    ) -> Result<Json<PerplexityResponse>, McpError> {
        let peer = context.peer;
        let token = context.meta.get_progress_token();
        let notify = move |progress: usize, message: String| {
            let ctx = token.as_ref().cloned().map(|token| (peer.clone(), token));
            async move {
                if let Some((peer, token)) = ctx {
                    let noti = ProgressNotificationParam::new(token, progress as f64)
                        .with_message(message);
                    if let Err(error) = peer.notify_progress(noti).await {
                        debug!("failed to send progress notification: {error}");
                    }
                }
            }
        };
        notify(0, "Starting web research.".to_string()).await;

        let mode = if params.reasoning { SearchMode::Reasoning } else { SearchMode::Auto };

        let model = if params.reasoning {
            self.reason_model.map(ModelPreference::from)
        } else {
            self.ask_model.map(ModelPreference::from)
        };

        let response = self.do_search(params, mode, model, &notify).await?;

        Ok(Json(response))
    }
}

// ---------------------------------------------------------------------------
// Server handler
// ---------------------------------------------------------------------------

#[tool_handler]
impl ServerHandler for PerplexityServer {
    fn get_info(&self) -> ServerInfo {
        let instructions = String::from(
            "Read-only web research server. Results reflect live web content and may differ \
             between calls. Latency: ~20-60s standard, ~60-180s with reasoning enabled.",
        );

        let server_info =
            Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(instructions)
            .with_server_info(server_info)
    }
}
