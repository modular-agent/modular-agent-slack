use std::collections::BTreeMap;
use std::env;
use std::sync::{Arc, Mutex, OnceLock};

use im::Vector;
use modular_agent_core::photon_rs::PhotonImage;
use modular_agent_core::{
    AsModule, Error, Message, ModularAgent, Module, ModuleContext, ModuleData, ModuleOutput,
    ModuleSpec, Result, Value, async_trait, modular_agent,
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
/// Messages that are empty after formatting, and partial streaming responses,
/// are skipped without posting.
///
/// # Configuration
/// - `channel`: The Slack channel name (e.g., "#general") or channel ID
/// - `show_tool_calls`: Render tool calls in messages as "Tool Call: <name>" lines
///
/// # Input
/// - `message`: String message or object with `text`, `blocks`, `thread_ts` fields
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
        let channel = config.get_string(CONFIG_CHANNEL)?;
        if channel.is_empty() {
            return Err(Error::InvalidValue("Channel not configured".to_string()));
        }
        let convert = config.get_bool_or(CONFIG_CONVERT_MARKDOWN, true);
        let show_tool_calls = config.get_bool_or_default(CONFIG_SHOW_TOOL_CALLS);

        // Skip partial streaming responses
        if let Some(msg) = value.as_message()
            && msg.streaming
        {
            return Ok(());
        }

        let token = get_token(self.ma())?;
        let client = get_client();
        let session = client.open_session(&token);
        let channel_id: SlackChannelId = channel.clone().into();

        // Handle image upload
        #[cfg(feature = "image")]
        if let Some(image) = value.as_image() {
            return upload_image_to_slack(&session, image, &channel_id, None, None).await;
        }

        // Handle Message with image
        #[cfg(feature = "image")]
        if let Some(msg) = value.as_message()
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
            return upload_image_to_slack(&session, image, &channel_id, initial_comment, None)
                .await;
        }

        let (text, blocks, thread_ts) = extract_message_content(&value, show_tool_calls)?;
        let text = if convert {
            mrkdwn::md_to_mrkdwn(&text)
        } else {
            text
        };
        if text.is_empty() && blocks.is_none() {
            return Ok(());
        }

        let content = SlackMessageContent::new().with_text(text);

        let mut request = SlackApiChatPostMessageRequest::new(channel_id, content);

        if let Some(ts) = thread_ts {
            request = request.with_thread_ts(ts.into());
        }

        if let Some(blocks_value) = blocks
            && let Ok(blocks_json) = serde_json::to_string(&blocks_value.to_json())
            && let Ok(slack_blocks) = serde_json::from_str::<Vec<SlackBlock>>(&blocks_json)
        {
            let content_with_blocks = SlackMessageContent::new()
                .with_text(request.content.text.unwrap_or_default())
                .with_blocks(slack_blocks);
            request = SlackApiChatPostMessageRequest::new(request.channel, content_with_blocks);
        }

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

fn extract_message_content(
    value: &Value,
    show_tool_calls: bool,
) -> Result<(String, Option<Value>, Option<String>)> {
    match value {
        Value::String(s) => Ok((s.to_string(), None, None)),
        Value::Message(msg) => Ok((format_message(msg, show_tool_calls), None, None)),
        Value::Object(obj) => {
            let text = obj
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let blocks = obj.get("blocks").cloned();
            let thread_ts = obj
                .get("thread_ts")
                .and_then(|v| v.as_str())
                .map(String::from);
            Ok((text, blocks, thread_ts))
        }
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
            Ok((texts.join("\n"), None, None))
        }
        _ => {
            let json = serde_json::to_string_pretty(&value.to_json()).unwrap_or_default();
            Ok((format!("```\n{}\n```", json), None, None))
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
///
/// # Configuration
/// - `channel`: Optional channel filter. If empty, listens to all channels.
///
/// # Output
/// - `value`: Object containing `message` (Message), `user`, `channel`, `ts`, `thread`, `thread_ts`.
///   `thread` names the thread the message belongs to and is always present: `thread_ts`
///   for a reply, `ts` for a message outside a thread. Use it as the `key` of an
///   Enter Instance to run each thread as an instance of its own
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
        let bot_session = client.open_session(&bot_token);
        let bot_user_id = bot_session
            .auth_test()
            .await
            .map_err(|e| Error::IoError(format!("Slack API error during auth_test: {}", e)))?
            .user_id;

        let config = self.configs()?;
        let channel_filter = config.get_string_or_default(CONFIG_CHANNEL);
        let channel_filter = if channel_filter.is_empty() {
            None
        } else {
            Some(channel_filter)
        };

        let app_token = get_app_token(self.ma())?;

        self.subscription = Some(subscribe(
            Hub::new(app_token, &bot_token, bot_user_id),
            self.id().to_string(),
            Subscriber {
                ma: self.ma().clone(),
                channel_filter,
            },
            |hub, shutdown_rx| {
                tokio::spawn(run_connection(client, hub, shutdown_rx));
            },
        ));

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
}

/// One Socket Mode connection and the Listener nodes it feeds, keyed by module id.
struct Hub {
    key: String,
    app_token: SlackApiToken,
    bot_user_id: SlackUserId,
    #[cfg(feature = "image")]
    bot_token: String,
    subscribers: Mutex<BTreeMap<String, Subscriber>>,
}

impl Hub {
    fn new(app_token: SlackApiToken, bot_token: &SlackApiToken, bot_user_id: SlackUserId) -> Self {
        Self {
            key: format!("{}\0{}", app_token.token_value.0, bot_token.token_value.0),
            app_token,
            bot_user_id,
            #[cfg(feature = "image")]
            bot_token: bot_token.token_value.0.clone(),
            subscribers: Mutex::new(BTreeMap::new()),
        }
    }
}

struct HubEntry {
    hub: Arc<Hub>,
    // Nothing is sent on it: dropping it with the entry ends the connection task.
    _shutdown_tx: mpsc::Sender<()>,
}

static HUB_MAP: OnceLock<Mutex<BTreeMap<String, HubEntry>>> = OnceLock::new();

fn get_hub_map() -> &'static Mutex<BTreeMap<String, HubEntry>> {
    HUB_MAP.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// A Listener node's place on a hub. Dropping it leaves the hub, which closes
/// the connection once no node is left.
struct Subscription {
    hub: Arc<Hub>,
    module_id: String,
}

/// Puts a node on the hub registered under `hub.key`. `hub` itself is used, and
/// `connect` called, only when no hub is registered under that key yet.
fn subscribe(
    hub: Hub,
    module_id: String,
    subscriber: Subscriber,
    connect: impl FnOnce(Arc<Hub>, mpsc::Receiver<()>),
) -> Subscription {
    let mut map = get_hub_map().lock().unwrap();
    let entry = map.entry(hub.key.clone()).or_insert_with(|| {
        let hub = Arc::new(hub);
        let (shutdown_tx, shutdown_rx) = mpsc::channel(1);
        connect(hub.clone(), shutdown_rx);
        HubEntry {
            hub,
            _shutdown_tx: shutdown_tx,
        }
    });
    let hub = entry.hub.clone();
    hub.subscribers
        .lock()
        .unwrap()
        .insert(module_id.clone(), subscriber);
    Subscription { hub, module_id }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        // Taken before the subscribers lock, as in `subscribe`, so that a node
        // cannot join the hub between its last node leaving and its removal.
        let mut map = get_hub_map().lock().unwrap();
        let mut subscribers = self.hub.subscribers.lock().unwrap();
        subscribers.remove(&self.module_id);
        if subscribers.is_empty() {
            remove_hub(&mut map, &self.hub);
        }
    }
}

/// Removes `hub` from the map, unless another hub has taken its key since.
fn remove_hub(map: &mut BTreeMap<String, HubEntry>, hub: &Arc<Hub>) {
    if map
        .get(&hub.key)
        .is_some_and(|entry| Arc::ptr_eq(&entry.hub, hub))
    {
        map.remove(&hub.key);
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
        // The hub leaves the map so that the next Listener to start opens a
        // connection of its own instead of joining one that never came up.
        remove_hub(&mut get_hub_map().lock().unwrap(), &hub);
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

        // Apply each node's channel filter
        let channel = msg_event.origin.channel.as_ref().map(|c| c.to_string());
        let targets: Vec<(String, ModularAgent)> = hub
            .subscribers
            .lock()
            .unwrap()
            .iter()
            .filter(
                |(_, subscriber)| match (&subscriber.channel_filter, &channel) {
                    (Some(filter), Some(channel)) => {
                        channel == filter || filter.ends_with(channel.as_str())
                    }
                    _ => true,
                },
            )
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

        if let Some(message) = slack_push_message_to_value(&msg_event, image) {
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
    use tokio::sync::mpsc::error::TryRecvError;

    use super::*;

    // The hub map is process-wide and tests run in parallel: each test uses an
    // app token, and so a key, of its own.
    fn hub(app_token: &str) -> Hub {
        Hub::new(
            SlackApiToken::new(SlackApiTokenValue(app_token.to_string())),
            &SlackApiToken::new(SlackApiTokenValue("bot-token".to_string())),
            SlackUserId("bot".to_string()),
        )
    }

    fn subscriber() -> Subscriber {
        Subscriber {
            ma: ModularAgent::new(),
            channel_filter: None,
        }
    }

    #[test]
    fn nodes_with_the_same_key_share_one_connection() {
        let mut opened = Vec::new();
        let a = subscribe(hub("share"), "a".into(), subscriber(), |_, rx| {
            opened.push(rx)
        });
        let b = subscribe(hub("share"), "b".into(), subscriber(), |_, rx| {
            opened.push(rx)
        });

        assert_eq!(opened.len(), 1);
        assert!(Arc::ptr_eq(&a.hub, &b.hub));
        assert_eq!(a.hub.subscribers.lock().unwrap().len(), 2);
    }

    #[test]
    fn nodes_with_different_keys_get_their_own_connection() {
        let mut opened = Vec::new();
        let a = subscribe(hub("own-1"), "a".into(), subscriber(), |_, rx| {
            opened.push(rx)
        });
        let b = subscribe(hub("own-2"), "b".into(), subscriber(), |_, rx| {
            opened.push(rx)
        });

        assert_eq!(opened.len(), 2);
        assert!(!Arc::ptr_eq(&a.hub, &b.hub));
    }

    #[test]
    fn the_connection_closes_when_the_last_node_leaves() {
        let mut opened = Vec::new();
        let a = subscribe(hub("close"), "a".into(), subscriber(), |_, rx| {
            opened.push(rx)
        });
        let b = subscribe(hub("close"), "b".into(), subscriber(), |_, rx| {
            opened.push(rx)
        });

        drop(a);
        assert_eq!(opened[0].try_recv(), Err(TryRecvError::Empty));
        assert_eq!(b.hub.subscribers.lock().unwrap().len(), 1);

        drop(b);
        assert_eq!(opened[0].try_recv(), Err(TryRecvError::Disconnected));

        let _c = subscribe(hub("close"), "c".into(), subscriber(), |_, rx| {
            opened.push(rx)
        });
        assert_eq!(opened.len(), 2);
    }

    #[test]
    fn a_connection_that_failed_to_start_is_not_joined() {
        let mut opened = Vec::new();
        let a = subscribe(hub("failed"), "a".into(), subscriber(), |_, rx| {
            opened.push(rx)
        });
        // What `run_connection` does when the listener fails to start.
        remove_hub(&mut get_hub_map().lock().unwrap(), &a.hub);

        let b = subscribe(hub("failed"), "b".into(), subscriber(), |_, rx| {
            opened.push(rx)
        });
        assert_eq!(opened.len(), 2);
        assert!(!Arc::ptr_eq(&a.hub, &b.hub));

        // Leaving the failed hub must not close the one that replaced it.
        drop(a);
        assert_eq!(opened[1].try_recv(), Err(TryRecvError::Empty));
    }

    fn thread_of(ts: &str, thread_ts: Option<&str>) -> Option<String> {
        let mut event = serde_json::json!({"ts": ts, "channel": "C1", "user": "U1", "text": "hi"});
        if let Some(thread_ts) = thread_ts {
            event["thread_ts"] = thread_ts.into();
        }
        let msg: SlackMessageEvent = serde_json::from_value(event).ok()?;
        let Some(Value::Object(obj)) = slack_push_message_to_value(&msg, None) else {
            return None;
        };
        obj.get("thread").and_then(|v| v.as_str()).map(String::from)
    }

    #[test]
    fn thread_is_the_parent_of_a_reply_and_the_message_itself_otherwise() {
        assert_eq!(thread_of("2.0", Some("1.0")).as_deref(), Some("1.0"));
        assert_eq!(thread_of("1.0", None).as_deref(), Some("1.0"));
    }
}
