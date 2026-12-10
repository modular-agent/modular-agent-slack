# modular-agent-slack

Slack Modules for [Modular Agent](https://github.com/modular-agent/modular-agent-core).

## Modules

### Slack/Post

Posts messages to Slack channels. Messages that are empty after formatting, and partial streaming responses, are skipped without posting.

**Configuration:**
- `channel`: Channel name (e.g., `#general`) or channel ID to post to when the input names none
- `convert_markdown`: Convert Markdown in the message to Slack mrkdwn (default: true)
- `show_tool_calls`: Render tool calls in messages as "Tool Call: \<name\>" lines (default: false)

**Input:**
- `message`: String, Message, array, image, or an object with these fields:
  - `message`: what to post — String, Message (with an image or not), or image
  - `channel`: the channel ID; the `channel` config when absent
  - `thread`: the `ts` of the thread's parent message, to reply in the thread
  - `blocks`: Block Kit blocks to post with the text

The object's keys are the ones the Listener emits, so a Listener value with `message` replaced by the reply goes back to the channel and thread it came from. To build one, zip the reply with the Listener value's `thread` and `channel` in a ZipToObject (`n`: 3, keys `message`, `thread`, `channel`).

### Slack/History

Fetches message history from a Slack channel.

**Configuration:**
- `channel`: Channel name or ID
- `limit`: Number of messages to fetch (default: 10)

**Input:**
- `unit`: Any value triggers fetching the history

**Output:**
- `values`: Array of message objects with `text`, `user`, `ts`, `thread_ts` fields

### Slack/Channels

Lists available Slack channels.

**Configuration:**
- `limit`: Number of channels to fetch (default: 100)

**Input:**
- `unit`: Any value triggers fetching the channel list

**Output:**
- `channels`: Array of channel objects with `id`, `name`, `is_private`, `is_archived`, `is_member`, `num_members`, `topic`, `purpose` fields

### Slack/Listener

Listens to Slack messages in real-time via Socket Mode. Outputs messages as they arrive. Listener nodes with the same app token and bot token share one Socket Mode connection, which closes when the last of them stops.

By default the Listener outputs only the messages addressed to the bot: those that mention it and direct messages. A message in a thread the bot was mentioned in is not addressed to it unless it mentions the bot again. Turn on `all` to output every message.

**Configuration:**
- `channel`: Optional channel filter. If empty, listens to all channels.
- `all`: Output every message, not only those addressed to the bot (default: false)

**Output:**

- `value`: Object containing `message` (Message), `user`, `channel`, `ts`, `thread`, `thread_ts`, `mentioned`, `direct`

`thread` names the thread the message belongs to and is always present: `thread_ts` for a reply, `ts` for a message outside a thread.

`mentioned` is true when the message mentions the bot by name; `@channel` and `@here` do not count. `direct` is true for a direct message with the bot.

**One instance per thread:**

To keep a separate history for each thread, put the modules that hold it in a frame with `key` set to `thread`, and connect the Listener to them from outside the frame:

```
Listener → [ Frame (key: thread): … ] → Post
```

### Slack/ToMessage

Converts Slack message objects into Messages for LLM modules.

**Input:**
- `value`: A Listener or History message object, or an array of them. A Listener object gives its `message`; a History object gives a user Message with its `text`.

**Output:**
- `message`: Message, or an array of Messages for an array input

## Setup

### Global Config or Environment Variables

- `SLACK_BOT_TOKEN`: Slack Bot User OAuth Token (starts with `xoxb-`)
- `SLACK_APP_TOKEN`: Slack App-Level Token with `connections:write` scope (starts with `xapp-`, required for Slack/Listener)

### Required Slack App Permissions

Bot Token Scopes:

- `channels:history` - View messages in public channels
- `channels:read` - View basic channel information
- `chat:write` - Send messages
- `chat:write.public` - Send messages to channels without joining
- `groups:read` - View basic information about private channels (optional)
- `groups:history` - View messages in private channels (optional)
- `im:history` - View direct messages with the bot (for Slack/Listener to receive direct messages)

Bot Events (Event Subscriptions, for Slack/Listener):

- `message.channels` - Messages in public channels
- `message.groups` - Messages in private channels (optional)
- `message.im` - Direct messages with the bot

## License

Apache-2.0 OR MIT
