# inputoutput — Project Plan

A terminal AI chat client written in Rust. You type natural text, it goes to a
configured OpenAI-compatible model, and the reply streams back into the terminal.

## Status

- [x] Requirements gathered and design decisions made (see below)
- [x] Rust toolchain installed by the user (see "Tooling setup (Linux)")
- [x] Milestone 1 — scaffold + config loading/creation with tests (17 tests, clippy/fmt clean)
- [x] Milestone 2 — non-streaming OpenAI client + basic REPL (32 tests total)
- [x] Milestone 3 — token-by-token streaming (44 tests total)
- [x] Milestone 4 — model picker, setup wizard, slash commands, multi-line input
  - [x] 4a line editor (reedline): multi-line keys, paste, history, Ctrl+C clears line
  - [x] 4b config saving (keep comments)
  - [x] 4c startup model picker, `/model`, `/models` (91 tests total)
  - [x] 4d wizard: `/add-model`, `/edit-model`, `/remove-model`
  - [x] Tab completion for slash commands and model names (user request)
- [x] Milestone 5 — polish, README, CI (Linux + macOS)
  - [x] README (install, config, usage, keys, troubleshooting)
  - [x] clippy (`-D warnings`) and fmt clean; `rust-version = "1.95"` (reedline needs it)
  - [x] GitHub Actions CI: fmt, clippy, tests on ubuntu + macos; `cargo check` on 1.95
  - [x] Release workflow: tag `vX.Y.Z` → draft release, binaries for Linux
        x86_64/aarch64 (built on Ubuntu 22.04, glibc 2.35) and macOS
        arm64/x86_64 (cross-built), `.tar.gz` + `.sha256`, then published
  - [x] First CI run green on GitHub (Linux, macOS, Rust 1.95), 2026-12-14
  - [x] First release `v0.1.0`, 2026-12-14 (all four binaries; the macOS arm64
        job was cancelled once while waiting for a runner, a re-run fixed it)
        Tested: Linux aarch64 binary here, macOS arm64 binary by the user (M5 Pro).

**Next step:** pick from the Todo list below (v0.6.0 released 2026-12-22; Homebrew tap live). Notes:
- The repo is SHA-1. The first GitHub repo was created as SHA-256 (GitHub
  preview since 2026-12-01) and `actions/checkout` couldn't fetch it, so the
  history was converted with `git fast-export | git fast-import` and pushed to
  a new repo with the same name (2026-12-14). Keep new repos on SHA-1.
- Editor is used when stdin is a terminal; piped input uses plain line
  reading (one line per message).
- Ctrl+C during a reply stops it and keeps the partial reply in the history
  (dropped if nothing arrived). At the editor prompt Ctrl+C clears the line.
- Saving: `config::save_edits(path, &[Edit::...])` re-reads the file, edits only
  the affected values via jsonc-parser's CST (comments, formatting and unknown
  properties stay), validates, then replaces the file atomically (0600,
  follows symlinks).
- Wizard (`src/wizard.rs`): questions go through the `Ui` trait; `TerminalUi`
  uses dialoguer, tests use `ScriptedUi`. The hidden key prompt is our own
  (dialoguer's Password reads a cooked line, where Ctrl+C neither cancels nor
  returns). While a wizard runs, Ctrl+C is captured like during a reply.
- In a terminal, a Ctrl+C *signal* while idle is ignored (only piped input
  quits on it): console raises SIGINT for Ctrl+C in prompts, and the handler
  could otherwise see it after the wizard already returned and quit.
- With no models configured the app starts and points to `/add-model`. With
  models but no active one it asks which to use (piped input: a hint to use
  `/model <name>`). `/model` keeps the conversation; only the model changes.
- Without a terminal, wizard steps still run but fail with "needs an
  interactive terminal" at the first question (`NoTerminal` UI), so
  `/model <name>` works with piped input.
- Tab completion: commands come from `chat::COMMANDS` (add new commands
  there; `takes_model: true` completes model names); model names are refreshed
  from the config before every prompt.
- Testing the editor needs a pseudo-terminal that answers the terminal
  queries reedline sends (`ESC[6n` cursor position, `ESC[c` device attributes).

---

## Todo (after v0.1.0)

Suggested order: model-ID list and `/copy` first, formatted replies after that,
the Homebrew tap once `--version` exists.

### Small
- [x] Nicer startup message: framed box with version, model and help
      (chosen by the user from three mockups), notices below in yellow;
      fits narrow terminals, no colour when piped or with `NO_COLOR`
      (`src/banner.rs`).
- [x] `--version` and `--help` command-line options (needed for bug reports and
      the Homebrew formula). Hand-written parsing in `src/cli.rs`, handled
      before the config is loaded; wrong usage exits with code 2.
- [x] `/copy`: put the last reply on the clipboard via OSC 52, so it works over
      SSH and in containers too. `/copy code` copies the last code block
      (`src/clipboard.rs`). Not done: `/copy N` for older replies.
- [x] `/retry`: send the last message again (after an error or a weak answer).
      Replaces the last turn (complete or stopped reply); after an error the
      message is simply resent. Uses the current model.

- [x] Release notes: `CHANGELOG.md` (Keep a Changelog: Added / Changed /
      Fixed per version, Unreleased at the top), written from the git
      history for 0.1.0 to 0.3.0. The release workflow takes the tag's
      section as the release text (`packaging/release-notes.sh`) and stops
      before building if it is missing. The assistant drafts the section
      from the commits as part of each release bump. Still open: the user
      pastes the sections into the existing GitHub releases (v0.1.0 to
      v0.3.0) by hand.

### Medium
- [x] Model ID from a list in `/add-model` / `/edit-model`: ask the server
      (`GET {base_url}/models`) and offer the IDs; fall back to typing when the
      server doesn't support it. The key is now asked before the model ID
      (listing may need it); 10 s timeout; Ctrl+C skips the list.
- [x] One-shot mode: `inputoutput "question"` and
      `git diff | inputoutput "write a commit message"` print the answer and
      exit. Plus `-m/--model NAME` for this run (chat too). Exit codes 0/1/2/130;
      `| head` ends quietly. Piped input without a question still chats line
      by line.
- [x] Files with `@path` in a message (instead of a `/file` command, as the
      user preferred): contents added below the text in a fenced block,
      quotes for spaces, `~/`, trailing punctuation ignored, Tab completes
      paths, text files up to 1 MB; a bad mention sends nothing. Also in
      one-shot mode (`src/attach.rs`).
- [x] Input history across sessions (on by default with a setting to turn
      off, the user's choice): reedline's `FileBackedHistory` in
      `$XDG_STATE_HOME/inputoutput/history` (default
      `~/.local/state/...`), 1000 entries by default (`history_size`,
      1 to 1,000,000, read at startup), file 0600 / folder 0700
      (`xdg::private_file`; reedline writes in place, so the mode stays).
      `/history` shows the file, `/history on|off` saves
      `save_input_history` and switches right away (the editor's history is
      swapped; Up keeps this session's inputs), `/history clear` empties
      memory and file. A file that can't be used falls back to
      session-only with a notice. Changes the original "session only"
      decision for input history; conversations stay session-only unless
      `/save`d. API keys never land there (own hidden prompt).
- [x] Keyboard shortcut for the model picker: Ctrl+X (the user's choice).
      reedline reports it as a host command (`Input::ChooseModel`); the
      picker runs and the typed text stays in the editor. Chosen because it
      is unbound in reedline (the user didn't want to replace any existing
      key: Alt+M and Ctrl+O already have functions) and works in every
      terminal; Alt keys need Option-as-Alt on macOS, which would block
      typing `@`, `[`, `{`, `|` on a Swedish layout. Ctrl+M is Enter in
      most terminals.
- [x] Formatted replies: each answer line streams in raw and is redrawn
      formatted when complete (cursor up over its wrapped rows, clear,
      print; lines taller than the screen stay raw). Headings, bold, italic,
      strikethrough, inline code, fenced code blocks (fences dimmed, code
      cyan, nothing formatted inside), bullets `•`, quotes, rules, links
      with the URL dimmed, escapes (`src/markdown.rs`). Only in a terminal
      with colours; one-shot, piped and `NO_COLOR` stay raw; `/copy` copies
      the raw text. The thinking stays unformatted (dimmed).
- [x] Syntax colours in code blocks: `syntect` with the `two-face`
      grammars (bat's set, ~220 languages, pure-Rust regex), line by line
      while the reply streams (`src/highlight.rs`). Colours are the
      terminal's 16 (the user's choice), so light and dark themes both work:
      a theme whose colours stand for terminal colour indexes. Unknown or
      missing language: cyan as before. Binary grew from 9.5 to 13.3 MB.
- [x] Tables and an off-switch for formatted replies. Table rows are held
      raw on screen (`markdown::Step::Hold`) and replaced by the aligned
      table when it ends (rounded border like the banner, chosen by the
      user; header bold, lines dimmed, `:--:` alignment,
      inline formatting in cells); wider than the terminal: one row per
      line. `/format on|off` saves `format_replies` (default on); `/format`
      and `/thinking` share one `Toggle`, and `config::Edit::SetFlag`
      saves any top-level on/off setting.
- [x] Show the "thinking" of reasoning models (DeepSeek-R1, Qwen3, ...):
      hidden by default (the user's choice after trying it); with
      `/thinking on` / `"show_thinking": true` (saved) dimmed with a `│`
      margin before the answer.
      Recognises `reasoning_content`, `reasoning` and `<think>` tags
      (`src/think.rs`); the thinking is never kept in the history, copied
      or printed in one-shot mode. Not handled: output with only a closing
      `</think>` (template put the opening tag in the prompt).
- [x] `/save [file]`: the conversation as Markdown (`src/save.rs`). No
      name: `$XDG_DATA_HOME/inputoutput/conversations/` (default
      `~/.local/share/...`, also on macOS, like the config's `~/.config`;
      chosen by the user to follow the XDG standard), named
      `YYYY-MM-DD-HHMM-<first words>.md`, `-2` if taken. With a name:
      relative to the current folder, `~/` expanded; a folder gets a
      generated name. Existing files: asks (terminal) or refuses (piped).
      Saves messages as typed (`Message::typed`, without `@` file contents)
      and each answer's model (`Message::model`); neither is sent. Local
      time via the `jiff` crate (also useful for the date tool). Possible
      later: `/load` to continue a saved conversation.
- [x] Homebrew tap: repo `andlo779/homebrew-tap` (one tap for all tools)
      with `Formula/inputoutput.rb` using the release binaries
      (`brew install andlo779/tap/inputoutput`, macOS and Linux). Tested by
      the user on macOS with v0.2.0. The release workflow's `homebrew` job
      regenerates the formula (`packaging/homebrew-formula.sh`) and pushes it
      to the tap with the deploy key in the secret `HOMEBREW_TAP_DEPLOY_KEY`.
      Not done: homebrew-core once the project is better known.

### Context (conversation length)
Every request sends the whole conversation (the APIs are stateless); the
model only sees what fits its context window, and Ollama silently drops
the oldest messages beyond its `num_ctx` (small by default).

- [x] Answer statistics (the user asked for the speed after answers):
      `/stats on|off` (default off, the user's choice; `show_stats`) shows
      "452 tokens · 7.5 s · 60 tok/s · first token after 0.4 s" dimmed
      after each complete answer. Counts from `usage` (requested with
      `"stream_options": {"include_usage": true}`; a server rejecting that
      is asked again without and remembered); without counts an estimate
      marked `~`. Writing time = first piece to end, summed over tool
      rounds; measured in `Client::stream` (`Answer::first_piece`,
      `elapsed`), collected in `Session::last_stats`.
- [x] Token display, in the prompt (the user's choice): `[local ·
      3.2k/32k] ❯` after the first answer, only in a terminal. Used =
      `prompt_tokens + completion_tokens` of the last request (else an
      estimate, `~`; after `/compact` an estimate until the next reply).
      Limit: per-model `context_window`, else asked from the server once
      per model and session after a reply (2 s each): `/v1/models`
      (`max_model_len` vLLM, `context_length` OpenRouter, `context_window`
      Groq), llama.cpp `/props` `n_ctx`, Ollama `/api/ps` `context_length`
      (the user's server; the real `num_ctx`), LM Studio `/api/v0/models`.
      Names match ignoring case and Ollama's `:latest`; with exactly one
      model loaded in Ollama, that one is used (it just answered). The
      user's config ID didn't match `qwen4:latest` exactly at first.
      Yellow warning once at 80 %, 95 % and over 100 % ("may drop the
      oldest messages"), reset by `/clear` and `/compact`.
- [x] `/compact [focus]`: the model summarises all but the last 2
      exchanges (the user's choice), using the current model without tools
      and a prompt asking for goals, preferences, decisions, facts, names,
      numbers, files, code and open questions, in the conversation's
      language. The summary streams in dimmed like thinking (heading
      "Summary"), but only with `/thinking on` (the user's choice: most
      users don't care about it). `/compact all [focus]` includes the last
      exchanges (the user's case: a 2000-word story was in them, so plain
      `/compact` had only ~61 tokens to work with). Below ~500 estimated
      tokens it says "too little to compact" without asking the model; the history becomes summary +
      acknowledgement (roles keep alternating; Gemma's template requires
      it) + the kept exchanges. Ctrl+C or an error changes nothing;
      `/retry` still works if the last turn was kept. Only replaces if the
      summary exchange is smaller than the messages (the user's first try:
      a short chat grew from ~222 to ~247 tokens); the prompt also asks for
      brevity. `/save` shows "Summary
      of the earlier conversation". Token numbers are estimates (4
      characters per token) until the token display exists. Not done:
      offering it automatically near the limit (needs the token display).

### Tools (function calling)
The user wants to build out tooling: the model asks inputoutput for
information, inputoutput answers, the model continues. Chosen over putting
the date into the system prompt. Order: the foundation, then the tools.

- [x] Tool calling foundation, following the standards (the user asked
      to): OpenAI function calling on the wire (`tools`, streamed
      `tool_calls` put together by index, `role: "tool"` results with
      `tool_call_id`; servers that send whole calls, no ids or object
      arguments work too). Tools are described like MCP tools (name,
      description, JSON Schema input) in `src/tools.rs`, so MCP can be
      added later. Agent loop in `Session::send`: up to 5 rounds (10 since MCP), the last
      without tools so the model must answer; the whole turn (tool rounds
      included) is kept, and `/retry`, errors and Ctrl+C undo all of it.
      Read-only tools run without asking (agent-harness convention; tools
      that change things would ask). Shown as a dim "⚙ <label>" line; not
      in one-shot output, `/copy` or `/save`. Servers that reject tools
      (400 etc. mentioning "tool"): resent without, a one-time note, and
      no tools for that model for the session. Per model `"tools": false`.
- [x] Tool 1, date and time: `get_current_datetime` returns date, weekday,
      time, IANA time zone and UTC offset (via `jiff`).
- [x] MCP client: use tools from Model Context Protocol servers (files,
      GitHub, databases, …) configured in the config, like agent tools do
      (Claude Code, Cursor, Zed). Tools that change things must ask the
      user before running. Decided with the user 2026-12-18:
      - Transports: stdio (local program) and Streamable HTTP (URL with
        optional headers). OAuth later.
      - Config: the standard `"mcpServers": {"name": {...}}` object (as in
        Claude Desktop / Cursor / server READMEs, pasteable): `command`,
        `args`, `env` or `url`, `headers`; plus our `allowed_tools`.
      - Approval: before each call show tool + arguments: Yes / Always for
        this tool (this session) / No. `allowed_tools` never ask.
      - Startup: all servers start in the background when the chat
        starts; tools offered to every model once ready (not to
        `"tools": false` models). `/mcp` lists servers, status, tools.
      - Library: `rmcp` (official Rust SDK; same reqwest 0.13).
      Built 2026-12-18 (`src/mcp.rs`): `Config::mcp_servers` (also
      `disabled`, `type`; `"sse"` rejected with a hint); `${VAR}` /
      `${VAR:-x}` expansion everywhere, `~/` in command/args. Started by
      main (`Mcp::start`, 60 s timeout), stderr to
      `$XDG_STATE_HOME/inputoutput/mcp/<name>.log`. Tools named
      `<server>__<tool>` (OpenAI charset, ≤64, hash suffix if changed);
      `tools/list_changed` re-lists. `Session::send_with` takes a
      `Toolset` and an approval callback; `Repl::reply` shares the view
      and output through a RefCell so the prompt (`ask_approval`: "⚙ X
      wants to run Y", pretty args ≤12 lines, Yes / Always / No) appears
      mid-reply; Ctrl+C there stops the reply (turn dropped, also when
      cancelled during a call). Without a terminal only allowed tools are
      offered. A message waits for starting servers (Ctrl+C skips);
      failures shown once before the prompt; `/mcp` lists them. Results:
      text parts joined, images etc. as placeholders, `isError` →
      "Error: ", cut at 100k characters. Not in one-shot mode. Tested in
      a real terminal with a local Python stdio server (npx downloads
      were blocked in the sandbox). Later: OAuth, one-shot, resources /
      prompts, a wizard.
- [x] ~~Tool 2, location~~, replaced by the profile below: location alone
      only lets a model guess the user's habits.
- [x] User profile (the user's design; triggered by "days until
      Christmas": the model assumed the 25th, Sweden celebrates on the
      24th). `"profile"` in the config: name, language for answers,
      region (country), units (metric / US / UK) and free text "about".
      Sent in the system prompt (static, so local servers' cache is
      unaffected; works without tool support) after the model's own
      prompt, as "About the user: …" (`Config::request_model`), in chat
      and one-shot mode. Per model `"share_profile": false` excludes it
      (asked in `/add-model` / `/edit-model` when a profile exists).
      Offered once at startup in a terminal: Yes / Not now / Never
      (`"ask_for_profile": false`); `/profile` any time, pre-filled. Not
      the date: that stays a tool.

### Next ideas (agreed 2026-12-16, before MCP)

Suggested order: the rest, as the user likes.

- [x] ~~Read from a pipe~~: already existed since v0.1.0 (piped text goes
      below the one-shot question; without a question, each piped line
      is one chat message).
- [x] `/load [file]`: continue a saved conversation. Reads the Markdown
      back (`save::parse`; works for all earlier saves): `## You` starts
      a message, the next heading the reply (named by it); in replies and
      summaries only `## You` ends them, headings in code fences never
      count. Without a file: choose from the conversations folder, newest
      first (20); a bare name is looked up there (`.md` optional).
      `-c/--continue` starts the chat with the newest save (not with a
      question: usage error). Replaces the current conversation.
- [x] Auto-save (user: on by default): after each reply (also a stopped
      one) and `/compact`, the conversation is written to its file in the
      conversations folder (`Session::file`, 0600 via `xdg::private_file`).
      Only in a terminal (piped chats leave no files); nothing for an empty
      chat; `/clear` starts a new file; `/load`/`-c` keep the file if it is
      in the conversations folder (else a new one). `/save` without a name
      writes to the same file. `"auto_save": false` / `/autosave off`.
      Failure: one warning per session. The folder is `Repl::conversations`
      (from main; tests use temp folders). Later maybe: a limit on how many
      conversations are kept.
- [x] `/edit [text]` and Ctrl+O (reedline's own default key for
      `OpenEditor`, inactive until a buffer editor is set: nothing
      overridden; now a host command, so Ctrl+O and `/edit` share one
      path): `$VISUAL`, `$EDITOR` (read once in main), else the config's
      `"editor"`, else ask once (user's idea; a container had no vi):
      installed of vi, vim, nvim, nano, emacs, micro, hx, or "Other" (a
      command), saved with `Edit::SetText`, plus a tip to set `$EDITOR`.
      Exit 127 = not found, with a hint. Run by `sh -c
      '<editor> "$@"'` so options work. File: state folder,
      `message-<pid>.md`, 0600, removed on exit. The result waits in the
      input line (Enter sends, Ctrl+C discards); an editor error changes
      nothing.
- [x] `/instructions` (user's name choice over `/system`: says what it
      does): change the instructions (system prompt) for this session
      only. No argument: the editor (like `/edit`, but via
      `InputSource::edit_text`, so the input line stays), pre-filled with
      the ones in use; `/instructions <text>` sets them (piped too); `show`;
      `reset`. Kept in `Session::instructions` (not reset by `/clear`, not
      saved), replacing every model's `system_prompt` (also after `/model`;
      `Some("")` = none); the profile is still appended (`chat::request_model`,
      used for replies and `/compact`). Wizards say "Instructions" now; the
      config key stays `system_prompt`.
- [x] Shorter `/help` (user, 2026-12-18: it's getting full, 42 lines
      with `/instructions`): `/help` as a grouped overview (Chat,
      Conversations, Models, Settings), one line per command, no
      sub-options, about 25 lines; `/help <command>` (e.g. `/help
      instructions`) for all forms, examples and what is saved; `/help
      keys` for the keyboard shortcuts. Tab completion texts stay.
      Done: `CommandInfo` has `group`, `summary` (overview line) and
      `details` (`/help NAME`), so overview, details and Tab completion
      come from one list; `/help shortcuts` (renamed from `keys`, which
      read like API keys; `keys`/`keyboard` still work), `/help files`; Tab completes
      topics after `/help `. Overview 27 lines; tests keep it ≤ 30 lines
      and every help line ≤ 80 columns.
- [ ] Ask several models: send the last question to another model
      (`/ask <model>` or `/compare`) to compare answers.
- [x] Images for vision models: `@photo.png` sends the image (OpenAI
      `image_url` content parts; text first, then images); the terminal
      shows only "Attached … (PNG image, size)". Recognised by the first
      bytes (PNG, JPEG, GIF, WebP), up to 20 MB (OpenAI's limit); HEIC,
      AVIF, BMP, TIFF etc. get a clear error. Kept in the history
      (`Message::images`, data URLs, never in `/save`, so `/load` can't
      bring them back), sent again with `/retry`; ~1000 tokens each in
      the estimate. Works in one-shot mode too.
      Models that reject images (user's idea): an error mentioning
      image/vision/multimodal/mmproj/"must be a string" on a request with
      images is `ImagesUnsupported`; the model's name goes into
      `Session::no_images` (session only, like `no_tools`) and its
      requests leave images out (`Wire(m, images)`, also `/compact`).
      Older images: resent at once without them, with a note. A new image
      in the message: error + hint (switch, `/retry`), no resend; a new
      image always tries again. Other API errors after sending images: a
      general hint.
- [ ] Reminders via an existing service over MCP (user, 2026-12-22):
      connect the MCP server of a reminders/calendar service the user
      already has (e.g. Google Calendar, Todoist, Apple Reminders,
      Home Assistant), so the model creates reminders there and the
      service's own app reminds on every device, phone included. No own
      server. Steps: pick a service, find a maintained MCP server for it,
      test create / list / delete with approval; then write a README
      example. Cloud services mostly need OAuth for remote servers (not
      built yet): until then, local servers with an API token. Privacy:
      reminder texts go to the service (and to the model if it is a cloud
      one), so private reminders only, no company data. Alternatives
      considered: in-app timers (only while open), OS scheduler +
      desktop notification (only on this computer), own server (too
      much work).
- [x] Shell tool (user, 2026-12-22): the model's `run_shell_command`
      (opt-in `"shell": true`; asks each time: Yes / Always allow the
      program + subcommand for the session / No; `"allowed_commands"`
      prefixes never ask, matched word by word, never with `; & | $ < > ( )`
      or backticks; no "always" for rm, sudo, kill, shells, …) and the
      user's `!command` (output shown live; not sent unless the user
      writes `@output` in a message, which attaches the last command's
      output like a file: user, 2026-12-22, sending by default was too
      much). User's shell (2026-12-22): like Claude Code, `$SHELL` (zsh
      or bash) runs once interactively on first use (10 s limit) and
      writes a snapshot (unalias first, functions, aliases, options,
      PATH) to a 0600 temp file, removed on quit; commands run as
      `zsh -c 'source "$1"; eval "$2"' shell FILE COMMAND` (bash also
      `shopt -s expand_aliases`); other shells or a failed snapshot:
      plain `sh`, with a note once. `src/shell.rs`: in
      the start folder, stdin closed, `exec 2>&1`, no pager/password
      prompts, own process group killed on Ctrl+C / 2 min timeout (via
      `kill -KILL -PGID`, no unsafe), output for the model ≤ 30k chars
      (start + last 10k). Without a terminal: only with allowed commands;
      not in one-shot mode. Claude Code and OpenCode run git through their
      shell tool, so this covers git too; dedicated git tools only if
      needed.
- [ ] Read-only built-in tools: `read_file`, `list_folder`,
      `search_files`, limited to the folder the app was started in.
      Decided 2026-12-22 (user): built-in, not MCP, for local files: that
      is what Claude Code (Read/Write/Edit/Glob/Grep) and OpenCode
      (read/write/edit/glob/grep/list) do; MCP stays for external
      services. Why: the app controls them (stay inside the folder,
      approval only for writes, diffs, undo), tool descriptions tuned
      for models (matters for small local ones), compact output (line
      numbers, long files cut, search results instead of whole files),
      no setup (no Node/npx, works offline, no extra process). Read-only
      first, so no approval needed; in `src/tools.rs` next to the date
      tool, offered when `"tools"` isn't false. Writing maybe later, only
      with a diff and approval (a chat app, not a coding agent). Open:
      hidden files and `.gitignore`, binary files, size limits, symlinks
      out of the folder.
- [x] ~~`/copy code`~~: already existed (`/copy code` copies the last
      code block).
- [x] Shell completions for bash, zsh and fish, installed by Homebrew,
      plus the short name `io` (user's idea). `--completions SHELL`
      prints a hand-written script (`src/completions.rs`; gh/rustup
      style): options, model names for `-m` via the hidden
      `--model-names` (reads the config only if it exists, prints nothing
      on errors), `--resume` files, `@` paths. Both names in every
      script. Formula: `io` link, `conflicts_with "io"` (Homebrew core's
      Io language), `generate_completions_from_executable`, plus `io`
      links for bash and fish (they load by command name). Archives get
      an `io` link; cargo users `ln -s`. bash and zsh tested in a pty
      (zsh both via eval and fpath); fish only written, not run.

---

## Acceptance criteria (from the task)

- Language: Rust
- Runs in Linux and macOS terminals
- Connection to the AI model follows the OpenAI API standard
  (`POST {base_url}/chat/completions`)
- Connection is configurable either inside the app or by editing a config file
  (`config.json` or `config.jsonc`)
- Config location:
  - `$HOME/.config/inputoutput/config.jsonc` if `$HOME/.config/` exists
  - otherwise `$HOME/.inputoutput/config.jsonc`
- The config file is generated on startup if it doesn't exist

## Design decisions (agreed)

| # | Topic | Decision |
|---|-------|----------|
| 1 | Models | Config holds **multiple models**; only **one is active** at a time. The user must **actively choose** the model. The **current model is always shown**. |
| 2 | UI | Line-based **REPL** (no full-screen TUI) |
| 3 | Output | **Token-by-token streaming** (SSE) |
| 4 | History | **Session only** (in memory, not saved to disk) |
| 5 | Input | **Multi-line input** with Shift+Enter and similar keys |

### Model selection behaviour
- **Startup:** a banner shows the active model. If `active_model` is empty or
  doesn't match a configured model, the user must pick one from a list before
  chatting.
- **Prompt:** always shows the current model, e.g. `[gpt-4o-mini] ❯`
- **Commands:**
  - `/model` opens a picker to switch. The choice is saved to the config and the
    session history is kept.
  - `/models` lists all configured models.
  - `/add-model`, `/edit-model`, `/remove-model` run the interactive wizard.
  - Other commands: `/clear` (reset conversation), `/help`, `/exit`
- **Ctrl+C:** stops the current reply without exiting. Ctrl+D or `/exit` quits.

### Multi-line input
In most terminals Shift+Enter sends the same byte as Enter, so no app can tell
them apart. The plan:
- **Terminals with the extended keyboard protocol** (kitty, WezTerm, Ghostty,
  foot, Alacritty, iTerm2 with "CSI u" enabled): Shift+Enter inserts a newline
  and Enter sends.
- **Every terminal:** Alt+Enter or Ctrl+J also insert a newline, and so does
  ending a line with `\`.
- **Pasted text** (bracketed paste) arrives as one block and is never sent
  halfway through.
- Arrow keys move between lines. Up/Down at the edges recall earlier inputs from
  this session.

## Config file

- Path resolution as in the acceptance criteria. If the folder already contains
  a `config.json`, it is read too (`config.jsonc` wins if both exist).
- Parsed as JSONC, so comments and trailing commas are allowed.
- On first start: create the directory and write a commented default template.
- The file is written with `0600` permissions because it can hold API keys.
- An API key can come from the file (`api_key`) or from an environment variable
  (`api_key_env`).
- JSON Schema for editors: `config.schema.json` is generated from the config
  types (schemars; the doc comments are the descriptions) and written next to
  the config at each start when it differs. New configs start with
  `"$schema": "./config.schema.json"`. Unknown keys are errors in the schema
  only; the app still ignores them. A copy sits in the repository root; a test
  keeps it current (`UPDATE_SCHEMA=1 cargo test`) and checks that typos are
  caught. Possible later: warn about unknown keys at startup too.

### Schema (default template)
```jsonc
{
  // Name of the model entry currently in use (must match a "name" below)
  "active_model": "gpt-4o-mini",
  "models": [
    {
      "name": "gpt-4o-mini",                 // your label, shown in the UI
      "base_url": "https://api.openai.com/v1",
      "model": "gpt-4o-mini",                // model ID sent to the API
      "api_key_env": "OPENAI_API_KEY",       // or "api_key": "sk-..."
      "temperature": 0.7,
      "system_prompt": "You are a helpful assistant."
    }
    // Example: a local Ollama server
    // ,{
    //   "name": "local-llama",
    //   "base_url": "http://localhost:11434/v1",
    //   "model": "llama3.1",
    //   "api_key": ""
    // }
  ]
}
```
Open point: these defaults are a proposal. Change them if you prefer others.

## Tech stack

| Concern | Crate | Why |
|---|---|---|
| Async runtime | `tokio` | Standard for async HTTP |
| HTTP | `reqwest` (features: `rustls-tls`, `json`, `stream`) | No OpenSSL needed, so Linux and macOS build the same way |
| SSE parsing | `eventsource-stream` (or a small hand-written parser) | Streaming replies |
| JSON / JSONC | `serde`, `serde_json`, `json_comments` / `jsonc-parser` | Reads `config.jsonc` |
| Home dir | `dirs` | Works on Linux and macOS |
| Line editor | `reedline` | Multi-line input, custom keybindings, keyboard enhancement protocol |
| Pickers / wizard | `dialoguer` | Model selection and setup prompts |
| Terminal colors | `crossterm` / `owo-colors` | |
| Errors | `anyhow`, `thiserror` | |
| Tests | `tempfile`, `wiremock` | Temporary HOME and a mock OpenAI server |

## Module layout
```
src/
  main.rs     – startup: resolve/load/create config, select model, run REPL
  config.rs   – path resolution, JSONC load/save, defaults, validation, 0600 perms
  client.rs   – OpenAI-compatible /chat/completions client (streaming + non-streaming)
  chat.rs     – REPL loop, session history, slash commands, Ctrl+C handling
  input.rs    – reedline setup: keybindings, multi-line, prompt with model name
  setup.rs    – interactive wizard: pick/add/edit/remove models
```

## Milestones

1. **Scaffold + config**: `cargo init`, config path resolution, JSONC parsing,
   default file generation, `0600` permissions. Unit tests with a temporary `HOME`.
2. **Client + basic REPL**: non-streaming chat completion, session history,
   readable errors (401, timeout, bad URL, unknown model).
3. **Streaming**: SSE token-by-token output, Ctrl+C cancels the current reply.
   Mock-server tests for both modes.
4. **Models + input**: startup model picker, model shown in the prompt, slash
   commands, wizard, multi-line input with reedline keybindings.
5. **Polish**: README (install, config, usage, keybindings), `cargo clippy` and
   `cargo fmt` clean, GitHub Actions CI on `ubuntu-latest` and `macos-latest`.

## Testing and privacy

- Tests run against a local mock server only.
- The developer assistant must not read or use the user's real config or API
  keys (org rule: no personal or company data sent to the LLM).

---

## Tooling setup (Linux)

### 1. Install a C compiler and linker
| Distro | Command |
|---|---|
| Debian / Ubuntu / Mint | `sudo apt update && sudo apt install -y build-essential curl` |
| Fedora / RHEL / Rocky | `sudo dnf install -y gcc curl` |
| Arch / Manjaro | `sudo pacman -S --needed base-devel curl` |
| openSUSE | `sudo zypper install -y gcc curl` |

### 2. Install Rust with rustup (as your normal user, not with sudo)
```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile default
```
This installs `rustc`, `cargo`, `rustfmt` and `clippy`.

Then add the standard library sources. rust-analyzer (editor support) needs
them; without them the editor marks valid code (`Ok`, `None`, ...) as errors:
```sh
rustup component add rust-src
```
On this dev machine the toolchain lives in `/usr/local/rustup` (owned by root,
no `sudo`), so `rust-src` must be added as root. Done 2026-12-14.

### 3. Load Rust into your shell (zsh)
```sh
echo 'source "$HOME/.cargo/env"' >> ~/.zshrc
source ~/.zshrc
```
For bash, use `~/.bashrc` instead.

### 4. Check the install
```sh
rustc --version      # 1.80 or newer
cargo --version
cargo clippy --version
cargo fmt --version
cc --version
```

### 5. Check network access to crates.io
```sh
curl -sI https://index.crates.io/config.json | head -1   # should contain 200
```
Hosts that must be reachable: `crates.io`, `index.crates.io`, `static.crates.io`.

**Not needed:** OpenSSL dev packages and `pkg-config` (the app uses rustls).

## Tooling setup (macOS)
```sh
xcode-select --install
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile default
source "$HOME/.cargo/env"
```
