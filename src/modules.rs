use std::collections::BTreeMap;
use std::env;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use im::Vector;
use modular_agent_core::photon_rs::PhotonImage;
use modular_agent_core::{
    AsModule, Error, Message, ModularAgent, Module, ModuleContext, ModuleData, ModuleOutput,
    ModuleSpec, Resource, Result, Value, async_trait, modular_agent,
};
use slack_morphism::prelude::*;
use tokio::sync::mpsc;
use tracing::error;

use crate::mrkdwn;

static CATEGORY: &str = "Slack";

static PORT_UNIT: &str = "unit";
static PORT_MESSAGE: &str = "message";
static PORT_VALUE: &str = "value";
static PORT_VALUES: &str = "values";
static PORT_CHANNELS: &str = "channels";

static CONFIG_ALL: &str = "all";
static CONFIG_CHANNEL: &str = "channel";
static CONFIG_LIMIT: &str = "limit";
static CONFIG_CONVERT_MARKDOWN: &str = "convert_markdown";
static CONFIG_SHOW_TOOL_CALLS: &str = "show_tool_calls";
static CONFIG_SLACK_BOT_TOKEN: &str = "slack_bot_token";
static CONFIG_SLACK_APP_TOKEN: &str = "slack_app_token";

type HyperConnector = SlackClientHyperConnector<SlackHyperHttpsConnector>;

static CLIENT: OnceLock<SlackClient<HyperConnector>> = OnceLock::new();

fn get_client() -> &'static SlackClient<HyperConnector> {
    CLIENT.get_or_init(|| {
        rustls::crypto::ring::default_provider()
            .install_default()
            .expect("Failed to initialize rustls crypto provider");
        SlackClient::new(
            SlackClientHyperConnector::new().expect("Failed to create Slack client HTTP connector"),
        )
    })
}

fn get_token(ma: &ModularAgent) -> Result<SlackApiToken> {
    let token_str = if let Some(global_token) = ma
        .get_global_configs(SlackPostModule::DEF_NAME)
        .and_then(|cfg| cfg.get_string(CONFIG_SLACK_BOT_TOKEN).ok())
        .filter(|key| !key.is_empty())
    {
        global_token
    } else {
        env::var("SLACK_BOT_TOKEN")
            .map_err(|_| Error::InvalidValue("SLACK_BOT_TOKEN not set".to_string()))?
    };

    Ok(SlackApiToken::new(SlackApiTokenValue(token_str)))
}

fn get_app_token(ma: &ModularAgent) -> Result<SlackApiToken> {
    let token_str = if let Some(global_token) = ma
        .get_global_configs(SlackListenerModule::DEF_NAME)
        .and_then(|cfg| cfg.get_string(CONFIG_SLACK_APP_TOKEN).ok())
        .filter(|key| !key.is_empty())
    {
        global_token
    } else {
        env::var("SLACK_APP_TOKEN")
            .map_err(|_| Error::InvalidValue("SLACK_APP_TOKEN not set".to_string()))?
    };

    Ok(SlackApiToken::new(SlackApiTokenValue(token_str)))
}

/// Module for posting messages to Slack channels.
///
/// An object names where the message goes, with the same keys the Listener emits:
/// replace `message` in a Listener value with the reply and the reply goes to the
/// message's channel and thread.
/// Messages that are empty after formatting, and partial streaming responses,
/// are skipped without posting.
///
/// # Configuration
/// - `channel`: The Slack channel name (e.g., "#general") or channel ID to post to
///   when the input names none
/// - `show_tool_calls`: Render tool calls in messages as "Tool Call: <name>" lines
///
/// # Input
/// - `message`: String, Message, array, image, or an object with
///   - `message`: what to post (String, Message, or image)
///   - `channel`: channel ID; the `channel` config when absent
///   - `thread`: `ts` of the thread's parent message, to reply in the thread
///   - `blocks`: Block Kit blocks to post with the text
#[modular_agent(
    title = "Post",
    category = CATEGORY,
    inputs = [PORT_MESSAGE],
    string_config(name = CONFIG_CHANNEL),
    boolean_config(name = CONFIG_CONVERT_MARKDOWN, default = true),
    boolean_config(name = CONFIG_SHOW_TOOL_CALLS, title = "Show Tool Calls", detail),
    custom_global_config(name = CONFIG_SLACK_BOT_TOKEN, type_ = "password", default = Value::string(""), title = "Slack Bot Token"),
)]
struct SlackPostModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for SlackPostModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, _ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let config = self.configs()?;
        let outgoing = Outgoing::from_value(&value);
        let channel = match outgoing.channel {
            Some(channel) => channel,
            None => config.get_string(CONFIG_CHANNEL)?,
        };
        if channel.is_empty() {
            return Err(Error::InvalidValue("Channel not configured".to_string()));
        }
        let convert = config.get_bool_or(CONFIG_CONVERT_MARKDOWN, true);
        let show_tool_calls = config.get_bool_or_default(CONFIG_SHOW_TOOL_CALLS);

        // Skip partial streaming responses
        if let Some(msg) = outgoing.body.and_then(|body| body.as_message())
            && msg.streaming
        {
            return Ok(());
        }

        let token = get_token(self.ma())?;
        let client = get_client();
        let session = client.open_session(&token);
        let channel_id: SlackChannelId = channel.into();

        // Handle image upload
        #[cfg(feature = "image")]
        if let Some(image) = outgoing.body.and_then(|body| body.as_image()) {
            return upload_image_to_slack(&session, image, &channel_id, None, outgoing.thread)
                .await;
        }

        // Handle Message with image
        #[cfg(feature = "image")]
        if let Some(msg) = outgoing.body.and_then(|body| body.as_message())
            && let Some(ref image) = msg.image
        {
            let text = format_message(msg, show_tool_calls);
            let initial_comment = if text.is_empty() {
                None
            } else if convert {
                Some(mrkdwn::md_to_mrkdwn(&text))
            } else {
                Some(text)
            };
            return upload_image_to_slack(
                &session,
                image,
                &channel_id,
                initial_comment,
                outgoing.thread,
            )
            .await;
        }

        let text = outgoing
            .body
            .map(|body| body_text(body, show_tool_calls))
            .unwrap_or_default();
        let text = if convert {
            mrkdwn::md_to_mrkdwn(&text)
        } else {
            text
        };
        let blocks = outgoing
            .blocks
            .and_then(|blocks| serde_json::from_value::<Vec<SlackBlock>>(blocks.to_json()).ok());
        if text.is_empty() && blocks.is_none() {
            return Ok(());
        }

        let request = post_request(channel_id, text, blocks, outgoing.thread);
        session
            .chat_post_message(&request)
            .await
            .map_err(|e| Error::IoError(format!("Slack API error: {}", e)))?;

        Ok(())
    }
}

#[cfg(feature = "image")]
async fn upload_image_to_slack(
    session: &SlackClientSession<'_, HyperConnector>,
    image: &PhotonImage,
    channel_id: &SlackChannelId,
    initial_comment: Option<String>,
    thread_ts: Option<String>,
) -> Result<()> {
    use slack_morphism::api::{
        SlackApiFilesComplete, SlackApiFilesCompleteUploadExternalRequest,
        SlackApiFilesGetUploadUrlExternalRequest, SlackApiFilesUploadViaUrlRequest,
    };

    // Convert image to PNG bytes
    let png_bytes = image.get_bytes();
    let filename = format!("image_{}.png", chrono::Utc::now().timestamp_millis());

    // Step 1: Get upload URL
    let upload_url_request =
        SlackApiFilesGetUploadUrlExternalRequest::new(filename.clone(), png_bytes.len());

    let upload_url_response = session
        .get_upload_url_external(&upload_url_request)
        .await
        .map_err(|e| Error::IoError(format!("Failed to get upload URL: {}", e)))?;

    // Step 2: Upload file content
    let upload_request = SlackApiFilesUploadViaUrlRequest::new(
        upload_url_response.upload_url,
        png_bytes,
        "image/png".to_string(),
    );

    session
        .files_upload_via_url(&upload_request)
        .await
        .map_err(|e| Error::IoError(format!("Failed to upload file: {}", e)))?;

    // Step 3: Complete upload
    let file_complete = SlackApiFilesComplete::new(upload_url_response.file_id.clone());
    let mut complete_request = SlackApiFilesCompleteUploadExternalRequest::new(vec![file_complete])
        .with_channel_id(channel_id.clone());

    if let Some(comment) = initial_comment {
        complete_request = complete_request.with_initial_comment(comment);
    }

    if let Some(ts) = thread_ts {
        complete_request = complete_request.with_thread_ts(ts.into());
    }

    session
        .files_complete_upload_external(&complete_request)
        .await
        .map_err(|e| Error::IoError(format!("Failed to complete upload: {}", e)))?;

    Ok(())
}

fn format_message(msg: &Message, show_tool_calls: bool) -> String {
    let mut parts: Vec<String> = vec![];
    let text = msg.text();
    if !text.is_empty() {
        parts.push(text);
    }
    if show_tool_calls && let Some(tool_calls) = &msg.tool_calls {
        for call in tool_calls {
            parts.push(format!("**Tool Call: {}**", call.function.name));
        }
    }
    parts.join("\n\n")
}

fn post_request(
    channel_id: SlackChannelId,
    text: String,
    blocks: Option<Vec<SlackBlock>>,
    thread: Option<String>,
) -> SlackApiChatPostMessageRequest {
    let mut content = SlackMessageContent::new().with_text(text);
    if let Some(blocks) = blocks {
        content = content.with_blocks(blocks);
    }
    let mut request = SlackApiChatPostMessageRequest::new(channel_id, content);
    if let Some(ts) = thread {
        request = request.with_thread_ts(ts.into());
    }
    request
}

/// What an input value asks Post to post, and where.
struct Outgoing<'a> {
    /// `None` for an object without `message`.
    body: Option<&'a Value>,
    blocks: Option<&'a Value>,
    channel: Option<String>,
    thread: Option<String>,
}

impl<'a> Outgoing<'a> {
    fn from_value(value: &'a Value) -> Self {
        let Value::Object(obj) = value else {
            return Self {
                body: Some(value),
                blocks: None,
                channel: None,
                thread: None,
            };
        };
        let id = |key: &str| {
            obj.get(key)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from)
        };
        Self {
            body: obj.get("message"),
            blocks: obj.get("blocks"),
            channel: id("channel"),
            thread: id("thread"),
        }
    }
}

fn body_text(value: &Value, show_tool_calls: bool) -> String {
    match value {
        Value::String(s) => s.to_string(),
        Value::Message(msg) => format_message(msg, show_tool_calls),
        Value::Array(arr) => {
            let texts: Vec<String> = arr
                .iter()
                .filter_map(|v| {
                    v.as_str().map(String::from).or_else(|| {
                        v.as_message()
                            .filter(|m| !m.streaming)
                            .map(|m| format_message(m, show_tool_calls))
                    })
                })
                .filter(|s| !s.is_empty())
                .collect();
            texts.join("\n")
        }
        _ => {
            let json = serde_json::to_string_pretty(&value.to_json()).unwrap_or_default();
            format!("```\n{}\n```", json)
        }
    }
}

/// Module for fetching message history from a Slack channel.
///
/// # Configuration
/// - `channel`: The Slack channel name or ID to fetch history from
/// - `limit`: Maximum number of messages to fetch (default: 10)
///
/// # Input
/// - `unit`: Any value triggers fetching the history
///
/// # Output
/// - `values`: Array of Slack message objects containing `text`, `user`, `ts`, etc.
#[modular_agent(
    title = "History",
    category = CATEGORY,
    inputs = [PORT_UNIT],
    outputs = [PORT_VALUES],
    string_config(name = CONFIG_CHANNEL),
    integer_config(name = CONFIG_LIMIT),
)]
struct SlackHistoryModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for SlackHistoryModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, _value: Value) -> Result<()> {
        let config = self.configs()?;
        let channel = config.get_string(CONFIG_CHANNEL)?;
        if channel.is_empty() {
            return Err(Error::InvalidValue("Channel not configured".to_string()));
        }

        let token = get_token(self.ma())?;
        let limit = config.get_integer_or_default(CONFIG_LIMIT);
        let limit = if limit <= 0 { 10 } else { limit as u16 };

        let client = get_client();
        let session = client.open_session(&token);

        let channel_id: SlackChannelId = channel.into();
        let request = SlackApiConversationsHistoryRequest::new()
            .with_channel(channel_id)
            .with_limit(limit);

        let response = session
            .conversations_history(&request)
            .await
            .map_err(|e| Error::IoError(format!("Slack API error: {}", e)))?;

        let messages: Vector<Value> = response
            .messages
            .iter()
            .map(slack_message_to_value)
            .collect();

        self.output(ctx, PORT_VALUES, Value::array(messages)).await
    }
}

fn slack_message_to_value(msg: &SlackHistoryMessage) -> Value {
    let mut obj = im::HashMap::new();

    // SlackHistoryMessage uses #[serde(flatten)] so fields are directly accessible
    if let Some(text) = &msg.content.text {
        obj.insert("text".into(), Value::string(text.clone()));
    }

    if let Some(user) = &msg.sender.user {
        obj.insert("user".into(), Value::string(user.to_string()));
    }

    obj.insert("ts".into(), Value::string(msg.origin.ts.to_string()));

    if let Some(thread_ts) = &msg.origin.thread_ts {
        obj.insert("thread_ts".into(), Value::string(thread_ts.to_string()));
    }

    Value::object(obj)
}

/// Module for listing Slack channels.
///
/// # Configuration
/// - `limit`: Maximum number of channels to fetch (default: 100)
///
/// # Input
/// - `unit`: Any value triggers fetching the channel list
///
/// # Output
/// - `channels`: Array of channel objects containing `id`, `name`, `is_private`, etc.
#[modular_agent(
    title = "Channels",
    category = CATEGORY,
    inputs = [PORT_UNIT],
    outputs = [PORT_CHANNELS],
    integer_config(name = CONFIG_LIMIT),
)]
struct SlackChannelsModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for SlackChannelsModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, _value: Value) -> Result<()> {
        let config = self.configs()?;
        let token = get_token(self.ma())?;
        let limit = config.get_integer_or_default(CONFIG_LIMIT);
        let limit = if limit <= 0 { 100 } else { limit as u16 };

        let client = get_client();
        let session = client.open_session(&token);

        let request = SlackApiConversationsListRequest::new().with_limit(limit);

        let response = session
            .conversations_list(&request)
            .await
            .map_err(|e| Error::IoError(format!("Slack API error: {}", e)))?;

        let channels: Vector<Value> = response
            .channels
            .iter()
            .map(slack_channel_to_value)
            .collect();

        self.output(ctx, PORT_CHANNELS, Value::array(channels))
            .await
    }
}

fn slack_channel_to_value(ch: &SlackChannelInfo) -> Value {
    let mut obj = im::HashMap::new();

    obj.insert("id".into(), Value::string(ch.id.to_string()));

    if let Some(name) = &ch.name {
        obj.insert("name".into(), Value::string(name.clone()));
    }

    // Access flags fields directly (they are Option<bool>)
    if let Some(is_private) = ch.flags.is_private {
        obj.insert("is_private".into(), Value::boolean(is_private));
    }

    if let Some(is_archived) = ch.flags.is_archived {
        obj.insert("is_archived".into(), Value::boolean(is_archived));
    }

    if let Some(is_member) = ch.flags.is_member {
        obj.insert("is_member".into(), Value::boolean(is_member));
    }

    if let Some(num_members) = ch.num_members {
        obj.insert("num_members".into(), Value::integer(num_members as i64));
    }

    if let Some(ref topic) = ch.topic {
        obj.insert("topic".into(), Value::string(topic.value.clone()));
    }

    if let Some(ref purpose) = ch.purpose {
        obj.insert("purpose".into(), Value::string(purpose.value.clone()));
    }

    Value::object(obj)
}

/// Module for listening to Slack messages in real-time via Socket Mode.
///
/// This module starts listening when activated and outputs messages as they arrive.
/// By default it outputs only the messages addressed to the bot: those that mention
/// it and direct messages. A message in a thread the bot was mentioned in is not
/// addressed to it unless it mentions the bot again.
///
/// # Configuration
/// - `channel`: Optional channel filter. If empty, listens to all channels.
/// - `all`: Output every message, not only those addressed to the bot
///
/// # Output
/// - `value`: Object containing `message` (Message), `user`, `channel`, `ts`, `thread`, `thread_ts`,
///   `mentioned`, `direct`.
///   `mentioned` is true when the message mentions the bot by name; `@channel` and
///   `@here` do not count. `direct` is true for a direct message with the bot.
///   `thread` names the thread the message belongs to and is always present: `thread_ts`
///   for a reply, `ts` for a message outside a thread. Use it as the `key` of a
///   frame to run each thread as an instance of its own. Post reads `message`,
///   `channel` and `thread` from an object, so the value with `message` replaced by
///   the reply goes back to the same channel and thread
///
/// # Required Tokens
/// - `SLACK_BOT_TOKEN`: Bot User OAuth Token (via global config or environment)
/// - `SLACK_APP_TOKEN`: App-Level Token with `connections:write` scope (via global config or environment)
#[modular_agent(
    title = "Listener",
    category = CATEGORY,
    shared,
    outputs = [PORT_VALUE],
    string_config(name = CONFIG_CHANNEL),
    boolean_config(name = CONFIG_ALL, title = "All Messages"),
    custom_global_config(name = CONFIG_SLACK_APP_TOKEN, type_ = "password", default = Value::string(""), title = "Slack App Token"),
)]
struct SlackListenerModule {
    data: ModuleData,
    subscription: Option<Subscription>,
}

#[async_trait]
impl AsModule for SlackListenerModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            subscription: None,
        })
    }

    async fn start(&mut self) -> Result<()> {
        let client = Arc::new(get_client().clone());

        let bot_token = get_token(self.ma())?;

        let config = self.configs()?;
        let channel_filter = config.get_string_or_default(CONFIG_CHANNEL);
        let channel_filter = if channel_filter.is_empty() {
            None
        } else {
            Some(channel_filter)
        };
        let all = config.get_bool_or_default(CONFIG_ALL);

        let app_token = get_app_token(self.ma())?;

        let key = (
            app_token.token_value.0.clone(),
            bot_token.token_value.0.clone(),
        );
        let subscription = subscribe(
            self.ma(),
            key,
            self.id().to_string(),
            Subscriber {
                ma: self.ma().clone(),
                channel_filter,
                all,
            },
            || async {
                let bot_user_id = client
                    .open_session(&bot_token)
                    .auth_test()
                    .await
                    .map_err(|e| {
                        Error::IoError(format!("Slack API error during auth_test: {}", e))
                    })?
                    .user_id;
                let hub = Arc::new(Hub::new(app_token.clone(), &bot_token, bot_user_id));
                let (shutdown_tx, shutdown_rx) = mpsc::channel(1);
                tokio::spawn(run_connection(client.clone(), hub.clone(), shutdown_rx));
                Ok(HubEntry {
                    hub,
                    _shutdown_tx: shutdown_tx,
                })
            },
        )
        .await?;
        self.subscription = Some(subscription);

        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        self.subscription = None;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Listener connections (keyed by app token + bot token)
// ---------------------------------------------------------------------------

struct Subscriber {
    ma: ModularAgent,
    channel_filter: Option<String>,
    all: bool,
}

impl Subscriber {
    fn wants(&self, channel: Option<&String>, addressed: Addressed) -> bool {
        let in_channel = match (&self.channel_filter, channel) {
            (Some(filter), Some(channel)) => {
                channel == filter || filter.ends_with(channel.as_str())
            }
            _ => true,
        };
        in_channel && (self.all || addressed.any())
    }
}

/// Whether a message is addressed to the bot.
#[derive(Clone, Copy, Default)]
struct Addressed {
    mentioned: bool,
    direct: bool,
}

impl Addressed {
    fn of(msg: &SlackMessageEvent, bot_user_id: &SlackUserId) -> Self {
        let text = msg.content.as_ref().and_then(|c| c.text.as_deref());
        Self {
            mentioned: text.is_some_and(|text| mentions_user(text, &bot_user_id.0)),
            direct: msg
                .origin
                .channel_type
                .as_ref()
                .is_some_and(|t| t.0 == "im"),
        }
    }

    fn any(self) -> bool {
        self.mentioned || self.direct
    }
}

/// Slack writes a mention as `<@U123>` or `<@U123|name>`; `@channel` and `@here`
/// are `<!channel>` and `<!here>`, so they never match.
fn mentions_user(text: &str, user_id: &str) -> bool {
    text.contains(&format!("<@{user_id}>")) || text.contains(&format!("<@{user_id}|"))
}

/// One Socket Mode connection and the Listener nodes it feeds, keyed by module id.
struct Hub {
    app_token: SlackApiToken,
    bot_user_id: SlackUserId,
    #[cfg(feature = "image")]
    bot_token: String,
    subscribers: Mutex<BTreeMap<String, Subscriber>>,
    /// Set when the connection failed to start.
    ended: AtomicBool,
}

impl Hub {
    fn new(app_token: SlackApiToken, bot_token: &SlackApiToken, bot_user_id: SlackUserId) -> Self {
        // Without the image feature the bot token is only part of the key.
        #[cfg(not(feature = "image"))]
        let _ = bot_token;
        Self {
            app_token,
            bot_user_id,
            #[cfg(feature = "image")]
            bot_token: bot_token.token_value.0.clone(),
            subscribers: Mutex::new(BTreeMap::new()),
            ended: AtomicBool::new(false),
        }
    }
}

/// What core holds for an app token and bot token: the hub and the hold on its
/// connection task.
struct HubEntry {
    hub: Arc<Hub>,
    // Nothing is sent on it: dropping it with the entry ends the connection task.
    _shutdown_tx: mpsc::Sender<()>,
}

/// A Listener node's place on a hub. Dropping it leaves the hub, which closes
/// the connection once no node is left.
struct Subscription {
    entry: Resource<HubEntry>,
    module_id: String,
}

/// Puts a node on the hub held under `key`. `open` is called only when no hub
/// is held under that key yet.
async fn subscribe<F, Fut>(
    ma: &ModularAgent,
    key: (String, String),
    module_id: String,
    subscriber: Subscriber,
    open: F,
) -> Result<Subscription>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<HubEntry>>,
{
    loop {
        let entry = ma.resource(key.clone(), &open).await?;
        // A connection that never came up is not joined: the node opens one
        // of its own.
        if entry.hub.ended.load(Ordering::Acquire) {
            entry.retire();
            continue;
        }
        entry
            .hub
            .subscribers
            .lock()
            .unwrap()
            .insert(module_id.clone(), subscriber);
        return Ok(Subscription { entry, module_id });
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.entry
            .hub
            .subscribers
            .lock()
            .unwrap()
            .remove(&self.module_id);
    }
}

async fn run_connection(
    client: Arc<SlackHyperClient>,
    hub: Arc<Hub>,
    mut shutdown_rx: mpsc::Receiver<()>,
) {
    let listener_environment =
        Arc::new(SlackClientEventsListenerEnvironment::new(client).with_user_state(hub.clone()));

    let socket_mode_callbacks =
        SlackSocketModeListenerCallbacks::new().with_push_events(push_events_handler);

    let socket_mode_listener = SlackClientSocketModeListener::new(
        &SlackClientSocketModeConfig::new(),
        listener_environment,
        socket_mode_callbacks,
    );

    if let Err(e) = socket_mode_listener.listen_for(&hub.app_token).await {
        error!("Socket mode listener failed to start: {}", e);
        hub.ended.store(true, Ordering::Release);
        return;
    }

    socket_mode_listener.start().await;

    // Wait for shutdown signal instead of using serve() which sets its own Ctrl-C handler
    shutdown_rx.recv().await;

    socket_mode_listener.shutdown().await;
}

async fn push_events_handler(
    event: SlackPushEventCallback,
    _client: Arc<SlackHyperClient>,
    states: SlackClientEventsUserState,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if let SlackEventCallbackBody::Message(msg_event) = event.event {
        let hub = {
            let storage = states.read().await;
            let Some(hub) = storage.get_user_state::<Arc<Hub>>() else {
                error!("Listener hub not found in storage");
                return Ok(());
            };
            hub.clone()
        };

        // Check if bot's own message
        if let Some(ref user) = msg_event.sender.user
            && user == &hub.bot_user_id
        {
            return Ok(());
        }

        let channel = msg_event.origin.channel.as_ref().map(|c| c.to_string());
        let addressed = Addressed::of(&msg_event, &hub.bot_user_id);
        let targets: Vec<(String, ModularAgent)> = hub
            .subscribers
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, subscriber)| subscriber.wants(channel.as_ref(), addressed))
            .map(|(module_id, subscriber)| (module_id.clone(), subscriber.ma.clone()))
            .collect();
        if targets.is_empty() {
            return Ok(());
        }

        // Download image if present
        #[cfg(feature = "image")]
        let image = download_first_image(&msg_event, &hub.bot_token).await;
        #[cfg(not(feature = "image"))]
        let image: Option<PhotonImage> = None;

        if let Some(message) = slack_push_message_to_value(&msg_event, addressed, image) {
            for (module_id, ma) in targets {
                // Waits while the connection is full, so a message is never
                // dropped because its consumer is behind.
                if let Err(e) = ma
                    .send_module_out(
                        module_id,
                        ModuleContext::new(),
                        PORT_VALUE.to_string(),
                        message.clone(),
                    )
                    .await
                {
                    error!("Failed to output message: {}", e);
                }
            }
        }
    }

    Ok(())
}

#[cfg(feature = "image")]
async fn download_first_image(msg: &SlackMessageEvent, bot_token: &str) -> Option<PhotonImage> {
    let files = msg.content.as_ref()?.files.as_ref()?;

    for file in files {
        let mimetype = file.mimetype.as_ref()?;
        if !mimetype.0.starts_with("image/") {
            continue;
        }

        let url = file
            .url_private_download
            .as_ref()
            .or(file.url_private.as_ref())?;

        match download_slack_file(url.as_str(), bot_token).await {
            Ok(bytes) => {
                let image = PhotonImage::new_from_byteslice(bytes);
                return Some(image);
            }
            Err(e) => {
                error!("Failed to download image: {}", e);
                continue;
            }
        }
    }

    None
}

#[cfg(feature = "image")]
async fn download_slack_file(url: &str, bot_token: &str) -> Result<Vec<u8>> {
    let client = reqwest::Client::new();
    let response = client
        .get(url)
        .header("Authorization", format!("Bearer {}", bot_token))
        .send()
        .await
        .map_err(|e| Error::IoError(format!("Failed to fetch file: {}", e)))?;

    if !response.status().is_success() {
        return Err(Error::IoError(format!(
            "Failed to download file: HTTP {}",
            response.status()
        )));
    }

    response
        .bytes()
        .await
        .map(|b| b.to_vec())
        .map_err(|e| Error::IoError(format!("Failed to read file bytes: {}", e)))
}

fn slack_push_message_to_value(
    msg: &SlackMessageEvent,
    addressed: Addressed,
    #[allow(unused_variables)] image: Option<PhotonImage>,
) -> Option<Value> {
    let text = msg
        .content
        .as_ref()
        .and_then(|c| c.text.clone())
        .unwrap_or_default();

    let channel = msg
        .origin
        .channel
        .as_ref()
        .map(|c| c.to_string())
        .unwrap_or_default();

    let ts = msg.origin.ts.to_string();

    let thread_ts = msg.origin.thread_ts.as_ref().map(|t| t.to_string());
    let thread = thread_ts.clone().unwrap_or_else(|| ts.clone());

    let user = msg.sender.user.as_ref().map(|u| u.to_string());

    #[cfg(feature = "image")]
    {
        let mut message = Message::user(text);
        message.image = image.map(Arc::new);

        let mut obj = im::HashMap::new();
        obj.insert("message".into(), Value::message(message));
        if let Some(user) = user {
            obj.insert("user".into(), Value::string(user));
        }
        obj.insert("channel".into(), Value::string(channel));
        obj.insert("ts".into(), Value::string(ts));
        obj.insert("thread".into(), Value::string(thread));
        if let Some(thread_ts) = thread_ts {
            obj.insert("thread_ts".into(), Value::string(thread_ts));
        }
        obj.insert("mentioned".into(), Value::boolean(addressed.mentioned));
        obj.insert("direct".into(), Value::boolean(addressed.direct));
        Some(Value::object(obj))
    }

    #[cfg(not(feature = "image"))]
    {
        let message = Message::user(text);

        let mut obj = im::HashMap::new();
        obj.insert("message".into(), Value::message(message));
        if let Some(user) = user {
            obj.insert("user".into(), Value::string(user));
        }
        obj.insert("channel".into(), Value::string(channel));
        obj.insert("ts".into(), Value::string(ts));
        obj.insert("thread".into(), Value::string(thread));
        if let Some(thread_ts) = thread_ts {
            obj.insert("thread_ts".into(), Value::string(thread_ts));
        }
        obj.insert("mentioned".into(), Value::boolean(addressed.mentioned));
        obj.insert("direct".into(), Value::boolean(addressed.direct));
        Some(Value::object(obj))
    }
}

/// Module for converting Slack messages to LLM Message format.
///
/// Converts Slack message objects (with `text`, `user`, `channel`, `ts` fields)
/// into Value::Message format suitable for LLM modules.
///
/// # Input
/// - `value`: Single Slack message object or array of Slack message objects
///
/// # Output
/// - `message`: Value::Message or array of Value::Message
#[modular_agent(
    title = "ToMessage",
    category = CATEGORY,
    inputs = [PORT_VALUE],
    outputs = [PORT_MESSAGE],
)]
struct SlackToMessageModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for SlackToMessageModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        if value.is_array() {
            let arr = value.as_array().unwrap();
            let messages: im::Vector<Value> = arr
                .iter()
                .filter_map(|v| slack_value_to_message(v).ok())
                .map(Value::message)
                .collect();
            self.output(ctx, PORT_MESSAGE, Value::array(messages)).await
        } else {
            let message = slack_value_to_message(&value)?;
            self.output(ctx, PORT_MESSAGE, Value::message(message))
                .await
        }
    }
}

fn slack_value_to_message(value: &Value) -> Result<Message> {
    match value {
        Value::String(s) => Ok(Message::user(s.to_string())),
        Value::Message(msg) => Ok(Message::clone(msg)),
        Value::Object(obj) => {
            // New format: check for "message" field first
            if let Some(msg) = obj.get("message").and_then(|v| v.as_message()) {
                return Ok(Message::clone(msg));
            }
            // Legacy format: use "text" field
            let text = obj
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Ok(Message::user(text))
        }
        _ => Err(Error::InvalidValue(
            "Expected string, message, or object for Slack message".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use modular_agent_core::{ContentBlock, MessageContent};
    use tokio::sync::mpsc::error::TryRecvError;

    use super::*;

    type Opened = Mutex<Vec<mpsc::Receiver<()>>>;

    /// Puts a node on the hub of `app_token`, opening a hub that records its
    /// shutdown receiver in `opened` instead of connecting.
    async fn join(
        ma: &ModularAgent,
        app_token: &str,
        module_id: &str,
        opened: &Opened,
    ) -> Subscription {
        let subscriber = Subscriber {
            ma: ma.clone(),
            channel_filter: None,
            all: false,
        };
        let key = (app_token.to_string(), "bot-token".to_string());
        subscribe(ma, key, module_id.to_string(), subscriber, || async {
            let (shutdown_tx, shutdown_rx) = mpsc::channel(1);
            opened.lock().unwrap().push(shutdown_rx);
            Ok(HubEntry {
                hub: Arc::new(Hub::new(
                    SlackApiToken::new(SlackApiTokenValue(app_token.to_string())),
                    &SlackApiToken::new(SlackApiTokenValue("bot-token".to_string())),
                    SlackUserId("bot".to_string()),
                )),
                _shutdown_tx: shutdown_tx,
            })
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn nodes_with_the_same_key_share_one_connection() {
        let (ma, opened) = (ModularAgent::new(), Opened::default());
        let a = join(&ma, "share", "a", &opened).await;
        let b = join(&ma, "share", "b", &opened).await;

        assert_eq!(opened.lock().unwrap().len(), 1);
        assert!(Arc::ptr_eq(&a.entry.hub, &b.entry.hub));
        assert_eq!(a.entry.hub.subscribers.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn nodes_with_different_keys_get_their_own_connection() {
        let (ma, opened) = (ModularAgent::new(), Opened::default());
        let a = join(&ma, "own-1", "a", &opened).await;
        let b = join(&ma, "own-2", "b", &opened).await;

        assert_eq!(opened.lock().unwrap().len(), 2);
        assert!(!Arc::ptr_eq(&a.entry.hub, &b.entry.hub));
    }

    #[tokio::test]
    async fn the_connection_closes_when_the_last_node_leaves() {
        let (ma, opened) = (ModularAgent::new(), Opened::default());
        let a = join(&ma, "close", "a", &opened).await;
        let b = join(&ma, "close", "b", &opened).await;

        drop(a);
        assert_eq!(
            opened.lock().unwrap()[0].try_recv(),
            Err(TryRecvError::Empty)
        );
        assert_eq!(b.entry.hub.subscribers.lock().unwrap().len(), 1);

        drop(b);
        assert_eq!(
            opened.lock().unwrap()[0].try_recv(),
            Err(TryRecvError::Disconnected)
        );

        let _c = join(&ma, "close", "c", &opened).await;
        assert_eq!(opened.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_connection_that_failed_to_start_is_not_joined() {
        let (ma, opened) = (ModularAgent::new(), Opened::default());
        let a = join(&ma, "failed", "a", &opened).await;
        // What `run_connection` does when the listener fails to start.
        a.entry.hub.ended.store(true, Ordering::Release);

        let b = join(&ma, "failed", "b", &opened).await;
        assert_eq!(opened.lock().unwrap().len(), 2);
        assert!(!Arc::ptr_eq(&a.entry.hub, &b.entry.hub));

        // Leaving the failed hub must not close the one that replaced it.
        drop(a);
        assert_eq!(
            opened.lock().unwrap()[1].try_recv(),
            Err(TryRecvError::Empty)
        );
    }

    fn thread_of(ts: &str, thread_ts: Option<&str>) -> Option<String> {
        let mut event = serde_json::json!({"ts": ts, "channel": "C1", "user": "U1", "text": "hi"});
        if let Some(thread_ts) = thread_ts {
            event["thread_ts"] = thread_ts.into();
        }
        let msg: SlackMessageEvent = serde_json::from_value(event).ok()?;
        let Some(Value::Object(obj)) =
            slack_push_message_to_value(&msg, Addressed::default(), None)
        else {
            return None;
        };
        obj.get("thread").and_then(|v| v.as_str()).map(String::from)
    }

    #[test]
    fn thread_is_the_parent_of_a_reply_and_the_message_itself_otherwise() {
        assert_eq!(thread_of("2.0", Some("1.0")).as_deref(), Some("1.0"));
        assert_eq!(thread_of("1.0", None).as_deref(), Some("1.0"));
    }

    #[test]
    fn a_listener_value_with_the_reply_in_message_goes_back_to_its_thread() {
        let event = serde_json::json!({
            "ts": "2.0", "thread_ts": "1.0", "channel": "C1", "user": "U1", "text": "hi"
        });
        let msg: SlackMessageEvent = serde_json::from_value(event).expect("a message event");
        let Some(Value::Object(mut obj)) =
            slack_push_message_to_value(&msg, Addressed::default(), None)
        else {
            panic!("the Listener emits an object");
        };
        let mut reply = Message::assistant(String::new());
        reply.content = MessageContent::Blocks(vec![
            ContentBlock::Thinking {
                thinking: "pondering".to_string(),
                signature: None,
                redacted: false,
            },
            ContentBlock::Text {
                text: "answer".to_string(),
            },
        ]);
        obj.insert("message".into(), Value::message(reply));
        let value = Value::Object(obj);

        let outgoing = Outgoing::from_value(&value);
        assert_eq!(outgoing.channel.as_deref(), Some("C1"));
        assert_eq!(outgoing.thread.as_deref(), Some("1.0"));
        let body = outgoing.body.expect("the object has a message");
        assert_eq!(body_text(body, false), "answer");
    }

    #[test]
    fn a_value_other_than_an_object_is_the_body_and_names_no_place() {
        let value = Value::string("hello");
        let outgoing = Outgoing::from_value(&value);
        assert_eq!(
            outgoing.body.map(|body| body_text(body, false)).as_deref(),
            Some("hello")
        );
        assert_eq!(outgoing.channel, None);
        assert_eq!(outgoing.thread, None);
    }

    #[test]
    fn blocks_keep_the_thread() {
        let blocks: Vec<SlackBlock> = serde_json::from_value(serde_json::json!([
            {"type": "section", "text": {"type": "mrkdwn", "text": "hi"}}
        ]))
        .expect("a section block");
        let request = post_request(
            "C1".into(),
            "hi".to_string(),
            Some(blocks),
            Some("1.0".to_string()),
        );
        assert_eq!(
            request.thread_ts.map(|ts| ts.to_string()).as_deref(),
            Some("1.0")
        );
        assert!(
            request
                .content
                .blocks
                .is_some_and(|blocks| blocks.len() == 1)
        );
    }

    #[test]
    fn a_mention_names_the_user_with_or_without_a_label() {
        assert!(mentions_user("<@U1> hi", "U1"));
        assert!(mentions_user("hi <@U1|bot>", "U1"));
        assert!(!mentions_user("<@U2> hi", "U1"));
        assert!(!mentions_user("<@U12> hi", "U1"));
        assert!(!mentions_user("<!channel> hi", "U1"));
        assert!(!mentions_user("<!here> hi", "U1"));
    }

    fn addressed(event: serde_json::Value) -> Addressed {
        let msg: SlackMessageEvent = serde_json::from_value(event).expect("a message event");
        Addressed::of(&msg, &SlackUserId("B1".to_string()))
    }

    #[test]
    fn a_message_is_addressed_by_a_mention_or_by_being_direct() {
        let mention = addressed(serde_json::json!({
            "ts": "1.0", "channel": "C1", "channel_type": "channel", "user": "U1", "text": "<@B1> hi"
        }));
        assert!(mention.mentioned && !mention.direct);

        let dm = addressed(serde_json::json!({
            "ts": "1.0", "channel": "D1", "channel_type": "im", "user": "U1", "text": "hi"
        }));
        assert!(!dm.mentioned && dm.direct);

        let other = addressed(serde_json::json!({
            "ts": "1.0", "channel": "C1", "channel_type": "mpim", "user": "U1", "text": "<!here> hi"
        }));
        assert!(!other.any());
    }

    #[test]
    fn a_node_takes_only_addressed_messages_unless_it_takes_all() {
        let ma = ModularAgent::new();
        let subscriber = |all| Subscriber {
            ma: ma.clone(),
            channel_filter: None,
            all,
        };
        let channel = Some("C1".to_string());
        let not_addressed = Addressed::default();
        let mentioned = Addressed {
            mentioned: true,
            direct: false,
        };

        assert!(!subscriber(false).wants(channel.as_ref(), not_addressed));
        assert!(subscriber(false).wants(channel.as_ref(), mentioned));
        assert!(subscriber(true).wants(channel.as_ref(), not_addressed));
    }
}
