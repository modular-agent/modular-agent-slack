# modular-agent-slack

[Modular Agent](https://github.com/modular-agent/modular-agent-core) 用の Slack モジュール。

## モジュール

### Slack/Post

Slack チャネルにメッセージを投稿します。整形後に空になるメッセージとストリーミング途中の部分メッセージは投稿せずスキップします。

**設定:**
- `channel`: 入力が送信先を指定しないときのチャネル名（例: `#general`）またはチャネルID
- `show_tool_calls`: メッセージ内のツール呼び出しを「Tool Call: \<name\>」行として表示（デフォルト: false）

**入力:**
- `message`: 文字列、Message、配列、画像、または次のフィールドを持つオブジェクト
  - `message`: 投稿する内容。文字列、Message（画像付きを含む）、または画像
  - `channel`: チャネルID。無ければ設定の `channel`
  - `thread`: スレッドの親メッセージの `ts`。指定するとスレッドに返信します
  - `blocks`: 本文と一緒に投稿する Block Kit のブロック

オブジェクトのキーは Listener の出力と同じなので、Listener の値の `message` を応答に差し替えて渡すと、元のチャネルとスレッドに返ります。組み立てるには、応答と Listener の値の `thread`・`channel` を ZipToObject（`n`: 3、キーは `message`・`thread`・`channel`）でまとめます。

### Slack/History

Slack チャネルのメッセージ履歴を取得します。

**設定:**
- `channel`: チャネル名またはID
- `limit`: 取得するメッセージ数（デフォルト: 10）

**入力:**
- `unit`: 任意の値で履歴取得をトリガー

**出力:**
- `messages`: `text`, `user`, `ts`, `thread_ts` フィールドを持つメッセージオブジェクトの配列

### Slack/Channels

利用可能な Slack チャネルの一覧を取得します。

**設定:**
- `limit`: 取得するチャネル数（デフォルト: 100）

**入力:**
- `unit`: 任意の値でチャネル一覧取得をトリガー

**出力:**
- `channels`: `id`, `name`, `is_private`, `is_archived`, `is_member`, `num_members`, `topic`, `purpose` フィールドを持つチャネルオブジェクトの配列

## セットアップ

### Global Configあるいは環境変数

- `SLACK_BOT_TOKEN`: Slack Bot User OAuth Token（`xoxb-` で始まる）

### 必要な Slack アプリ権限

Bot Token Scopes:
- `channels:history` - パブリックチャネルのメッセージを閲覧
- `channels:read` - チャネルの基本情報を閲覧
- `chat:write` - メッセージを送信
- `chat:write.public` - 参加していないチャネルにメッセージを送信
- `groups:read` - プライベートチャネルの基本情報を閲覧（任意）
- `groups:history` - プライベートチャネルのメッセージを閲覧（任意）

## ライセンス

Apache-2.0 OR MIT
