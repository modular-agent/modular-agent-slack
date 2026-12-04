# modular-agent-slack

Slack Modules for [Modular Agent](https://github.com/modular-agent/modular-agent-core).

## Modules

### Slack/Post

Posts messages to Slack channels. Messages that are empty after formatting, and partial streaming responses, are skipped without posting.

**Configuration:**
- `channel`: Channel name (e.g., `#general`) or channel ID
- `show_tool_calls`: Render tool calls in messages as "Tool Call: \<name\>" lines (default: false)

**Input:**
- `message`: String message, or object with `text`, `blocks`, `thread_ts` fields

### Slack/History

Fetches message history from a Slack channel.

**Configuration:**
- `channel`: Channel name or ID
- `limit`: Number of messages to fetch (default: 10)

**Input:**
- `unit`: Any value triggers fetching the history

**Output:**
- `messages`: Array of message objects with `text`, `user`, `ts`, `thread_ts` fields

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

**Configuration:**
- `channel`: Optional channel filter. If empty, listens to all channels.

**Output:**

- `value`: Object containing `message` (Message), `user`, `channel`, `ts`, `thread`, `thread_ts`

`thread` names the thread the message belongs to and is always present: `thread_ts` for a reply, `ts` for a message outside a thread.

**One instance per thread:**

To keep a separate history for each thread, put the modules that hold it between an Enter Instance with `key` set to `thread` and an Exit Instance:

```
Listener → Enter Instance (key: thread) → … → Exit Instance → Post
```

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

## License

Apache-2.0 OR MIT
