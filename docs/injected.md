## Injected backend

Pick **Injected** in Connections and WeeChatRS opens the networks on your Injected account through Injected's public API (`https://injected-irc.com/api/v1`). The IRC connections stay open on Injected's servers. WeeChatRS reads an event stream for what happens there and makes REST calls to send. No Electron, no browser window.

### Setting up

1. On injected-irc.com, open **Account settings → API tokens** and create a token. Give it the **read** and **send** scopes. Add **manage** too if you want `/connect`, `/reconnect` and `/disconnect` to work from WeeChatRS.
2. Copy the token. It starts with `inj_pat_` and Injected shows it once.
3. In WeeChatRS, add or edit an **Injected** connection and paste it into **API token**. Tick **Save token in keychain** to keep it in the system's credential store, never in the profile file.

A token keeps working after a password change. Revoke it on the same page and the next call WeeChatRS makes is refused, and it stops there without retrying. If WeeChatRS says the token lacks a scope, make a new one with read and send. Session tokens from earlier WeeChatRS versions (the ones from the old sign-in window or the desktop-app import) don't work with the API, so replace them.

Injected allows five open event streams per token. Each WeeChatRS profile keeps one open, so give other tools a token of their own.

### What works

- Your saved networks load, with joined channels, topics, modes, nick lists, history and read positions. A network that's offline gets a line in its server buffer saying so.
- Nick colours follow the theme, and IRC bold, italic, underline and colours are drawn with the same renderer as the IRC backend.
- Channel messages, private messages, notices and actions go both ways. `/query nick` opens a private conversation with its stored history. Text longer than the API's 400-byte limit goes out as several messages.
- *Load older messages* pages back with Injected's own cursor and stops at the start of the history. History isn't shown twice. A dropped stream reconnects with backoff and reloads what it missed, because Injected doesn't replay events.
- Read positions sync both ways, so a buffer you read in WeeChatRS reads as read in Injected's own apps too.
- Commands: `/join`, `/part`, `/query`, `/msg`, `/me`, `/nick`, `/topic`, `/whois`, `/ctcp`, `/list`, `/away` and `/raw`. Any other command goes to the server as a raw line, so `/kick`, `/mode`, `/op`, `/invite`, `/notice`, `/who` and the operator commands work. Hide, unhide and close are in each buffer's right-click menu.
- A message shows the moment you send it. If Injected refuses it, the connection log says why in plain words (network not connected, rate limit, missing scope) and the line stays in the buffer.
- You see others typing. Yours isn't sent, because the API has no way to send it.
- In a network's server buffer, `/connect` connects a saved network that's offline, `/reconnect` retries it and `/disconnect` takes it offline upstream. These need the manage scope. Disconnecting the WeeChatRS profile only closes its event stream.
- The lag display times one small API call a minute. It measures the trip to Injected, not to the IRC networks behind it.

Create and configure networks in Injected's own client. This backend has no account management, billing, scripting, voice or end-to-end encrypted private messages.

### Limits

Injected allows 120 API calls a minute per token, and 30 lines a minute to IRC. WeeChatRS waits out a refusal and tries the same call again, so a long multi-line paste is slower than on a plain IRC connection but arrives in order. Loading history and nick lists for many channels after a reconnect can take a few seconds for the same reason.

Pasting several lines offers a PrivateBin link, as on the other backends (Settings → File sharing). The API has no paste service of its own.

### Development checks

`cargo test --bin weechat-rs injected` covers the event parser, the calls each command makes, history paging, read sync and a local mock of the API with its event stream. A check against a real account is still to do.
