# Changelog

All notable changes to inputoutput. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.6.0] - 2026-12-22

### Added

- Conversations are saved automatically after each reply, one file per
  conversation in `~/.local/share/inputoutput/conversations/`, readable
  only by you. `/autosave off` turns it off.
- `/edit` and Ctrl+O write a message in your editor (`$VISUAL` or
  `$EDITOR`, like `git commit`). If neither is set, the app asks once
  which editor to use and saves it in the config. The text then waits in
  the input line, so you can check it before Enter sends it.
- `/load` continues a saved conversation: choose one of your saved
  conversations, the last changed first, or give a file. `inputoutput -c`
  (or `--continue`) starts the chat with the conversation you had last.
- The app tells the terminal whether a reply is being written, has
  finished or failed (OSC 7501 program status), so terminals that support
  it can show it, e.g. in the tab. `"status_reports": false` in the config
  turns it off.
- After a terminal restart, each chat can continue its own conversation:
  the app tells terminals that support the Program Resume Protocol
  (OSC 7577), such as Rex, to run `inputoutput --resume <file>`. The
  README shows the trust rule Rex needs.
- `inputoutput --resume FILE` starts the chat with a saved conversation.
- Send images to models that can see: `what is in @photo.png?` sends the
  picture (PNG, JPEG, GIF or WebP, up to 20 MB) as an image, in the chat
  and in one-shot mode. It stays in the conversation for follow-up
  questions. A model that can't see gets the conversation without the
  images for the rest of the session; other models still get them.
- `io` is a short name for `inputoutput`. Homebrew and the release
  archives include it.
- Shell completions for bash, zsh and fish: options, model names after
  `-m`, files after `--resume` and paths after `@`. Homebrew installs
  them; `inputoutput --completions SHELL` prints the script.
- Shell commands: a line starting with `!` runs a command and shows its
  output, without sending it to the model; `@output` in a message sends
  the last command's output with it. Commands run in your shell (zsh or
  bash) with your aliases and functions.
- Models can run shell commands too, if you turn it on with
  `"shell": true`. Each command asks first, with a session "Always" for
  simple commands; `"allowed_commands"` lists the ones that run without
  asking. They stop after 2 minutes, and Ctrl+C stops them.
- Tools from MCP servers: add local (stdio) or remote (Streamable HTTP)
  servers under `"mcpServers"` in the config, in the same shape as Claude
  Desktop and Cursor. Each tool asks before it runs, unless it's in the
  server's `allowed_tools`. `/mcp` lists the servers and their tools.
- `/instructions` changes what models are told to do, for this session
  only: in your editor, directly (`/instructions Answer in haiku.`),
  `show` or `reset`.
- A JSON Schema for the config file (`config.schema.json`, written next
  to it). Editors that support it underline misspelled keys and explain
  each one when you hover over it.

### Changed

- `/help` is shorter and grouped by topic. `/help COMMAND` explains one
  command, and `/help shortcuts`, `/help files` and `/help shell` cover the
  rest.
- `/save` without a file name writes to the conversation's file in the
  conversations folder (the one auto-save uses), instead of a new file
  each time. Files there are now readable only by you.

## [0.5.0] - 2026-12-16

### Added

- Syntax colours in code blocks for about 220 languages. They use your
  terminal theme's colours, so they suit light and dark themes.
- The prompt shows how full the context is, e.g. `[local · 3.2k/32k] ❯`,
  with a warning at 80 % and 95 % of the limit. The limit is asked from
  the server (Ollama, llama.cpp, vLLM, LM Studio, OpenRouter, …) or set
  per model with `context_window`.
- `/stats on` shows tokens and speed after each answer, e.g. "452 tokens ·
  7.5 s · 60 tok/s · first token after 0.4 s". Token counts come from the
  server (`stream_options.include_usage`); servers without them get an
  estimate.
- `/compact` summarises the conversation so far to make room in the
  model's context; your last 2 exchanges stay word for word. With
  `/thinking on` the summary is shown dimmed; `/compact all` includes the
  last exchanges too, and a few more words say what matters most.
- Tools: models can look up your local date and time
  (`get_current_datetime`) when a question needs it, shown as "⚙ checked
  the date and time". Uses standard OpenAI function calling; models whose
  server rejects tools answer without them, and `"tools": false` turns
  them off for a model.
- A profile tells models about you: name, language for answers, where you
  live, units and anything else (e.g. "we celebrate Christmas on 24
  December"). Offered once at the first start, `/profile` changes it any
  time; per model, `share_profile` decides whether it gets the profile.
- Your inputs are kept across sessions, like a shell's history: Up and
  Ctrl+R find what you typed before. Stored in
  `~/.local/state/inputoutput/history` (owner-only). `/history off` keeps
  them for the session only, `/history clear` deletes them. The last 1000
  inputs are kept; `history_size` in the config changes that.
- Ctrl+X opens the model picker; the text you are typing stays in the
  input.
- `/save` writes the conversation to a Markdown file, by default in
  `~/.local/share/inputoutput/conversations/` (XDG data folder); `/save
  notes.md` picks the file. Existing files are never replaced without
  asking.
- Tables in replies are shown with a border and aligned columns once they
  are complete.
- `/format off` turns formatting of replies off, `/format on` back on; the
  choice is saved as `format_replies` in the config.

## [0.4.0] - 2026-12-16

### Added

- Replies are formatted: headings, bold, italic, strikethrough, lists,
  quotes, links and code in colour. Each line is redrawn formatted as soon
  as it is complete. One-shot mode, piped output and `NO_COLOR` keep the
  plain text, and `/copy` copies the original Markdown.
- Reasoning models (DeepSeek-R1, Qwen3, Gemma 4, ...) can show their thinking
  dimmed before the answer. `/thinking on` turns it on, `/thinking off` hides
  it again; the choice is saved as `show_thinking` in the config (hidden by
  default). The thinking is never sent back to the model, copied or printed
  in one-shot mode.

## [0.3.0] - 2026-12-16

### Added

- Send files with a message by mentioning them: `explain @src/main.rs`.
  Tab completes the path; quotes allow spaces (`@"my notes.txt"`). Works in
  one-shot mode too.
- Homebrew: `brew install andlo779/tap/inputoutput`. The formula is updated
  automatically with each release.

### Changed

- Both macOS binaries are built in one release job, so a release waits for
  fewer runners.

## [0.2.0] - 2026-12-15

### Added

- One-shot mode: `inputoutput "question"` prints the answer and exits; text
  piped in is added below the question. `-m/--model NAME` picks a model for
  one run.
- `--version` and `--help`.
- `/retry` sends your last message again and replaces the answer.
- `/copy` puts the last reply on the clipboard (OSC 52, works over SSH);
  `/copy code` copies only its last code block.
- `/add-model` and `/edit-model` offer the model IDs the server lists.

### Changed

- The startup message is a framed box with the version, the active model
  and a short hint; warnings appear below it.

## [0.1.0] - 2026-12-14

First release.

### Added

- Chat with any OpenAI-compatible server (`/chat/completions`), with
  replies streaming in token by token. Ctrl+C stops a reply.
- Several models in one config file (`config.jsonc`, comments allowed); the
  active one is shown in the prompt. `/model`, `/models` and a model picker
  at startup.
- `/add-model`, `/edit-model` and `/remove-model` change the config from
  inside the app, keeping comments and formatting.
- Multi-line input (Shift+Enter, Alt+Enter, Ctrl+J, `\` at the line end),
  input history and Tab completion of commands and model names.
- Binaries for Linux and macOS (x86_64 and ARM) on every release.

[Unreleased]: https://github.com/andlo779/inputoutput/compare/v0.6.0...HEAD
[0.6.0]: https://github.com/andlo779/inputoutput/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/andlo779/inputoutput/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/andlo779/inputoutput/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/andlo779/inputoutput/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/andlo779/inputoutput/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/andlo779/inputoutput/releases/tag/v0.1.0
