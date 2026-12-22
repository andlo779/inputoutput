# inputoutput

A small terminal chat client for AI models. You type, the reply streams back
token by token. It talks to any server that speaks the OpenAI chat API
(`POST {base_url}/chat/completions`): OpenAI itself, Ollama, LM Studio,
llama.cpp, vLLM, OpenRouter and many more.

```
╭─ inputoutput 0.2.0 ──────────────────────╮
│  model   local                           │
│          llama3.1 · localhost:11434      │
│  help    /help · Ctrl+D quits            │
╰──────────────────────────────────────────╯

[local] ❯ Write a haiku about terminals
Blinking cursor waits,
...
```

- Several models in one config file; one is active and always shown in the
  prompt. Switch with `/model` or Ctrl+X without losing the conversation.
- Add, change and remove models from inside the app, or edit the config file
  by hand. Comments in the file are kept when the app saves it.
- Replies are formatted: headings, **bold**, *italic*, lists, quotes,
  links, and code blocks with syntax colours for about 220 languages.
- Send files along with a message: `explain @src/main.rs`, and images to
  models that can see: `what is in @photo.png?`.
- Models can use tools: they look up today's date and time when a
  question needs it.
- Reasoning models (DeepSeek-R1, Qwen3, Gemma 4, ...) can show their
  thinking dimmed before the answer (`/thinking on`).
- Multi-line input, Tab completion for commands, model names and file paths.
- Runs on Linux and macOS. The conversation lives in memory only, unless
  you save it as Markdown with `/save`.

## Install

### Homebrew (macOS and Linux)

```sh
brew install andlo779/tap/inputoutput
```

Update later with `brew upgrade inputoutput`. Homebrew also installs the
short name `io` and the shell completions (see
[Short name and completions](#short-name-and-completions)).

### Download a binary

Each [release](https://github.com/andlo779/inputoutput/releases) has
ready-made binaries:

| System | File |
|---|---|
| Linux, x86_64 | `inputoutput-<version>-x86_64-unknown-linux-gnu.tar.gz` |
| Linux, ARM (aarch64) | `inputoutput-<version>-aarch64-unknown-linux-gnu.tar.gz` |
| macOS, Apple Silicon | `inputoutput-<version>-aarch64-apple-darwin.tar.gz` |
| macOS, Intel | `inputoutput-<version>-x86_64-apple-darwin.tar.gz` |

Unpack it and put `inputoutput` (and `io`, its short name) somewhere on
your `PATH`, for example:

```sh
tar -xzf inputoutput-*.tar.gz
mkdir -p ~/.local/bin && mv inputoutput-*/inputoutput inputoutput-*/io ~/.local/bin/
```

Each file has a `.sha256` next to it; `shasum -a 256 -c <file>.sha256`
checks the download.

**macOS:** the binaries are not signed by Apple. If you downloaded with a
browser, macOS blocks the first start; allow it under System Settings →
Privacy & Security, or remove the download mark with
`xattr -d com.apple.quarantine ~/.local/bin/inputoutput`. Downloads with
`curl` are not affected.

The Linux binaries need glibc 2.35 or newer (Ubuntu 22.04, Debian 12,
Fedora 36 and later).

### Build from source

You need Rust 1.95 or newer. If you don't have it, install it with
[rustup](https://rustup.rs) (on macOS run `xcode-select --install` first):

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Then install inputoutput:

```sh
cargo install --git https://github.com/andlo779/inputoutput
```

or, from a clone of this repository:

```sh
cargo install --path .
```

This puts the `inputoutput` binary in `~/.cargo/bin`. No OpenSSL is needed.
For the short name `io`: `ln -s inputoutput ~/.cargo/bin/io`.

### Short name and completions

`io` is a short name for `inputoutput`: `io "What is a monad?"` works
the same. Homebrew and the downloaded archives include it. The Io
programming language also has an `io` command, so Homebrew won't install
both.

Tab completes the options, the model names after `-m`, the file after
`--resume`, and paths after `@` in a question, for both names. Homebrew
sets this up for bash, zsh and fish (bash needs the `bash-completion`
package). Otherwise add one line to your shell's config:

| Shell | File | Line |
|---|---|---|
| bash | `~/.bashrc` | `eval "$(inputoutput --completions bash)"` |
| zsh | `~/.zshrc`, after `compinit` | `eval "$(inputoutput --completions zsh)"` |
| fish | `~/.config/fish/config.fish` | `inputoutput --completions fish \| source` |

## First start

```sh
inputoutput
```

On the first start the app creates a config file with one example model
(`gpt-4o-mini` on OpenAI) and tells you where it is.

- **Using OpenAI:** set your key in the environment, `export OPENAI_API_KEY=sk-...`,
  and start chatting.
- **Using something else** (for example a local Ollama): type `/add-model`
  and answer the questions. Most servers list their models
  (`GET {base_url}/models`), so you can pick the model ID from a list; if the
  server doesn't, you type it. Then remove the example with `/remove-model`.

## Config file

The file is `~/.config/inputoutput/config.jsonc`. If `~/.config` doesn't exist,
it is `~/.inputoutput/config.jsonc`. A `config.json` in the same folder is
read when there is no `config.jsonc`.

The file is JSON with comments (`//`, `/* */`) and trailing commas allowed. It
is created with permissions `0600`, because it can contain API keys.

```jsonc
{
  // The model in use; must match a "name" below
  "active_model": "local",
  "models": [
    {
      "name": "local",                          // your label, shown in the prompt
      "base_url": "http://localhost:11434/v1",  // Ollama
      "model": "llama3.1"                       // model ID sent to the server
    },
    {
      "name": "gpt-4o-mini",
      "base_url": "https://api.openai.com/v1",
      "model": "gpt-4o-mini",
      "api_key_env": "OPENAI_API_KEY",
      "temperature": 0.7,
      "system_prompt": "You are a helpful assistant."
    }
  ]
}
```

| Field | Required | Meaning |
|---|---|---|
| `name` | yes | Your label for the entry. Must be unique. |
| `base_url` | yes | Server address up to the API version, e.g. `https://api.openai.com/v1`. `/chat/completions` is added by the app. |
| `model` | yes | The model ID the server expects. |
| `api_key` | no | The key itself, stored in the file. |
| `api_key_env` | no | Name of an environment variable that holds the key. Used when `api_key` is not set. |
| `temperature` | no | 0 to 2. Lower is more focused, higher more varied. Left out = server default. |
| `system_prompt` | no | The model's instructions (often called the system prompt), sent before the conversation, e.g. the tone or language of the answers. `/instructions` changes them for one session (see [Instructions](#instructions)). |
| `context_window` | no | How many tokens the model can take in, e.g. `32768`. Only needed if the server doesn't say (see [Long conversations](#long-conversations)). |
| `tools` | no | `false`: don't offer tools to this model (see [Tools](#tools)). Default: offered. |
| `share_profile` | no | `false`: this model doesn't get your profile (see [Your profile](#your-profile)). Default: it does. |

These settings sit next to `active_model` instead of in a model entry:

| Field | Default | Meaning |
|---|---|---|
| `show_thinking` | `false` | Show the thinking of reasoning models. `/thinking on` / `off` changes it. |
| `format_replies` | `true` | Format Markdown in replies. `/format on` / `off` changes it. |
| `show_stats` | `false` | Show tokens and speed after each answer. `/stats on` / `off` changes it. |
| `editor` | none | The editor for `/edit` and Ctrl+O if `$VISUAL` and `$EDITOR` aren't set; asked the first time. |
| `auto_save` | `true` | Save each conversation automatically. `/autosave on` / `off` changes it. |
| `status_reports` | `true` | Tell the terminal when a reply is being written, finished or failed (see [Terminal support](#terminal-support)). |
| `save_input_history` | `true` | Keep your inputs across sessions. `/history on` / `off` changes it. |
| `profile` | none | What models are told about you; set up with `/profile` (see below). |
| `mcpServers` | none | MCP servers whose tools models can use (see [MCP servers](#mcp-servers)). |
| `shell` | `false` | Let models run shell commands, each after asking (see [Shell commands](#shell-commands)). |
| `allowed_commands` | none | Commands models may run without asking, e.g. `["git status", "ls"]`. |
| `ask_for_profile` | `true` | `false` after you chose "don't ask again" for the profile question at startup. |
| `history_size` | `1000` | How many inputs the history keeps (1 to 1000000); the oldest go first. |

Without any key, requests are sent without authentication, which is what
local servers like Ollama expect.

If `active_model` is empty or names a model that isn't in the list, the app
asks which model to use when it starts.

### Checking the config in your editor

Next to the config the app keeps `config.schema.json`, a
[JSON Schema](https://json-schema.org) of every key, rewritten when an update
adds keys. A config that starts with

```jsonc
{
  "$schema": "./config.schema.json",
```

is checked while you type in editors that read JSON Schemas (VS Code; Neovim,
Helix, Zed with the JSON language server): misspelled keys like `"comand"` or
`"mcpServer"` are underlined, and hovering a key shows what it does. New
configs have the line already; add it at the top of an older one. The app
itself still ignores keys it doesn't know.

Changes made by hand are read on the next start. Changes made in the app
(`/model`, `/add-model`, ...) are saved right away.

## Usage

```sh
inputoutput                    # start the chat
inputoutput "What is a monad?" # answer one question and exit (see below)
inputoutput -m local           # or --model: use another model for this run
inputoutput -c                 # or --continue: continue the last saved conversation
inputoutput --resume FILE      # continue this saved conversation
inputoutput --version          # or -V: print the version
inputoutput --completions zsh  # print the completion script (bash, zsh, fish)
io                             # the short name works everywhere too
inputoutput --help             # or -h: options and where the config file is
```

Type a message and press Enter. While a reply streams in, Ctrl+C stops it;
the part that arrived stays in the conversation.

### Formatted replies

Models answer in Markdown. The app shows it formatted: headings and
`**bold**` in bold, `*italic*`, `~~strikethrough~~`, lists with `•`, quotes
with a margin, `---` as a line, tables with a border and aligned columns, links as
underlined text with the address after it, and code in colour. Code blocks keep their ``` fences (dimmed), so
copying a block with the mouse gives valid Markdown.

Code blocks that name their language (```` ```rust ````, ```` ```py ````,
```` ```toml ````, ...) get syntax colours. They use the 16 colours of your
terminal theme, so they fit light and dark themes alike: keywords magenta,
strings green, numbers yellow, functions blue, types cyan, comments grey.
About 220 languages are known (the set the `bat` tool uses); other code
blocks are shown in a single colour.

Each line appears as it streams in and is redrawn formatted once it is
complete. Table rows appear as they arrive, and the whole table is redrawn
with aligned columns when it ends (a table wider than the terminal keeps
one row per line instead). Formatting is only used in an interactive terminal with colours:
one-shot mode, piped output and `NO_COLOR=1` print the text exactly as the
model wrote it, and `/copy` always copies that original text. `/format off`
turns formatting off (saved in the config), `/format on` back on.

### Sending files

Mention a file with `@` and its contents are sent with the message:

```
[local] ❯ What does @src/main.rs do? Compare it with @old/main.rs
Attached src/main.rs (183 lines, 5.9 KB)
Attached old/main.rs (120 lines, 3.4 KB)
```

- Paths are relative to the folder you started the app in; `~/` is your
  home folder. Put paths with spaces in quotes: `@"my notes.txt"`.
- Tab after `@` completes the path.
- The files stay in the conversation, so you can ask follow-up questions
  about them. `/retry` sends them again.
- Text files up to 1 MB. If a file is missing, is a folder or isn't text,
  nothing is sent; press Up to fix the message.
- Images (PNG, JPEG, GIF and WebP, up to 20 MB) are sent as images, for
  models that can see (vision models such as Gemma 3, Qwen2.5-VL or
  GPT-4o). The app recognises them by their contents, not their name. Like
  files, they stay in the conversation for follow-up questions, so every
  later message sends them again. With llama.cpp the model needs its
  vision file (`--mmproj`).
- If a model can't see, its server rejects the image. A picture in the
  message you just sent can't be answered without it: switch to a model
  that can see (Ctrl+X) and `/retry`. For older pictures in the
  conversation, the app sends it again without them and says so. Either
  way the app remembers for the session: that model gets the conversation
  without images, other models still with them. Attaching a new picture
  tries again.

  ```
  [local] ❯ What is in @~/Pictures/receipt.jpg? Sum it up.
  Attached ~/Pictures/receipt.jpg (JPEG image, 1.8 MB)
  ```
- `@` only counts at the start of a word, so `name@example.com` is just text.

### Commands

| Command | |
|---|---|
| `/model [name]` | Switch the model. Without a name you get a list. The conversation continues. |
| `/models` | List the models; `*` marks the active one. |
| `/edit [text]` | Write a message in your editor (see below). |
| `/retry` | Send your last message again and replace the answer. Uses the current model, so `/model other` then `/retry` compares models. |
| `/copy [code]` | Copy the last reply to the clipboard; `/copy code` copies only its last code block. |
| `/save [file]` | Save the conversation as a Markdown file (see below). |
| `/load [file]` | Continue a saved conversation: choose one, or give a file (see below). |
| `/autosave [on\|off]` | Save conversations automatically, or not (saved in the config). |
| `/instructions [text]` | What models are told to do, for this session only: opens your editor; `show` prints them, `reset` goes back to each model's own (see below). |
| `/profile` | Set up or change what models are told about you (see below). |
| `/mcp` | List the MCP servers, their state and tools (see below). |
| `/history [on\|off\|clear]` | Keep your inputs across sessions, or only for this one; `clear` deletes them (see below). |
| `/thinking [on\|off]` | Show or hide the thinking of reasoning models (saved in the config). |
| `/stats [on\|off]` | Show tokens and speed after each answer (saved in the config). |
| `/format [on\|off]` | Turn formatting of replies on or off (saved in the config). |
| `/add-model` | Add a model (asks for name, URL, key, model ID, ...). The model ID can be picked from the list the server offers. |
| `/edit-model [name]` | Change a model. |
| `/remove-model [name]` | Remove a model. |
| `/compact [all] [focus]` | Replace all but the last 2 exchanges (`all`: everything) by a summary, to make room (see below). |
| `/clear` | Start a new conversation. |
| `/help [topic]` | List the commands by group. `/help COMMAND` tells more about one (every form, examples, what is saved), e.g. `/help compact`; `/help shortcuts` lists the keyboard shortcuts, `/help files` explains `@`, `/help shell` the `!` commands and the shell tool. Tab completes the topics. |
| `/exit` | Quit (Ctrl+D also works). |
| `!command` | Run a shell command and see its output; `@output` sends it with a message (see [Shell commands](#shell-commands)). |

### Keyboard shortcuts

| Key | |
|---|---|
| Enter | Send |
| Shift+Enter | New line (terminals with the kitty keyboard protocol, see below) |
| Alt+Enter, Ctrl+J | New line (every terminal) |
| `\` at the end of a line, then Enter | Continue on the next line |
| Ctrl+X | Choose the model; what you typed stays in the input |
| Ctrl+O | Write the message in your editor, starting with what you typed |
| Tab, Shift+Tab | Complete commands, model names and `@` paths, move through the choices |
| Up / Down | Move between lines; at the first/last line, recall earlier inputs (also from earlier sessions) |
| Ctrl+R | Search earlier inputs |
| Ctrl+C | Stop the reply / clear the input / cancel a wizard |
| Ctrl+D | Quit (on an empty line) |

Pasted text arrives as one block, so a pasted multi-line text is never sent
halfway.

**Writing in your editor:** for long messages, `/edit` (or Ctrl+O, which
starts with what you typed so far) opens your editor. Like `git commit`, it
uses `$VISUAL`, else `$EDITOR`; values with options work, e.g.
`EDITOR="code --wait"`. If neither is set, the app asks once which of the
installed editors to use (or another command) and saves it in the config as
`"editor"`; setting `$EDITOR` in your shell (e.g. `export EDITOR=nvim` in
`~/.zshrc`) is the better way, as git and other tools use it too. Save and
close the editor, and the text is in the input line: Enter sends it, Ctrl+C
discards it. Quitting the editor with an
error (vim's `:cq`) changes nothing. The text is written to a file only you
can read (in `~/.local/state/inputoutput/`), removed when you quit.

**Shift+Enter** only works in terminals that report it separately from Enter
(kitty keyboard protocol): for example kitty, WezTerm, Ghostty, foot and
Alacritty, or iTerm2 with "Report keys using CSI u" turned on. In other
terminals use Alt+Enter or Ctrl+J.

**Alt on macOS:** in Terminal.app and iTerm2, Alt+Enter needs "Use Option as
Meta key" (Terminal.app: Settings → Profiles → Keyboard; iTerm2: Profiles →
Keys → Left Option key: Esc+). Ctrl+J always works.

### Tools

Models only know what was in their training data, so they don't know
today's date. inputoutput gives them tools to look things up, using the
standard way for these servers (OpenAI function calling, supported by
Ollama, llama.cpp, vLLM, LM Studio, OpenRouter and OpenAI). When a model
uses one, you see it:

```
[local] ❯ How many days until Christmas?
⚙ checked the date and time
It's 16 December, so Christmas Eve is in 8 days.
```

| Tool | What it gives the model |
|---|---|
| `get_current_datetime` | Your local date, weekday, time and time zone |

These built-in tools only read information, so they run without asking.
A model can use tools a few times in a row for one message (at most 10
rounds).

Not every model can use tools. If the server rejects them, inputoutput
says so once and answers without them for the rest of the session. To
never offer tools to a model, set `"tools": false` for it. With llama.cpp,
tools need the server to be started with `--jinja`; with vLLM, with
`--enable-auto-tool-choice` and a `--tool-call-parser`.

### MCP servers

More tools come from [MCP](https://modelcontextprotocol.io) servers: files,
GitHub, databases, search and many more. Add them to the config under
`"mcpServers"`, in the same shape Claude Desktop, Cursor and most server
READMEs use, so their examples can be pasted in:

```jsonc
"mcpServers": {
  // A local program, spoken to over stdin/stdout
  "files": {
    "command": "npx",
    "args": ["-y", "@modelcontextprotocol/server-filesystem", "~/notes"],
    "env": {},                              // extra environment variables
    "allowed_tools": ["read_text_file"]     // these run without asking
  },
  // A remote server (Streamable HTTP)
  "docs": {
    "url": "https://example.com/mcp",
    "headers": {"Authorization": "Bearer ${DOCS_TOKEN}"}
  }
}
```

| Key | |
|---|---|
| `command`, `args`, `env` | A local server: the program (found on `PATH`), its arguments and extra environment variables. A leading `~/` in `command` and `args` is your home folder. |
| `url`, `headers` | A remote server: its Streamable HTTP address (often ending in `/mcp`) and headers sent with every request. The older SSE transport isn't supported. |
| `allowed_tools` | Tools that run without asking; `["*"]` allows all of this server's tools. |
| `disabled` | `true`: don't start it. |
| `type` | Optional, `stdio` or `http`; written by some apps. |

`${VAR}` (or `${VAR:-default}`) anywhere in these values is replaced by the
environment variable, so tokens can stay out of the config file.

The servers start in the background when the chat starts; a message sent
while one is still starting waits for it (Ctrl+C answers without it). Their
tools go to every model that uses tools, named `<server>__<tool>`. Before a
tool runs, you see what it wants to do and decide:

```
[local] ❯ What's on my todo list?
⚙ files wants to run read_text_file
  {
    "path": "/home/alex/notes/todo.md"
  }
? Allow it? ›
❯ Yes
  Always allow read_text_file (this session)
  No
⚙ used read_text_file (files)
Buy milk, call the dentist.
```

"No" tells the model that you didn't allow it. Ctrl+C stops the reply.
Without a terminal (piped input), only the tools in `allowed_tools` are
offered. One-shot mode (`inputoutput "question"`) doesn't start MCP servers.

`/mcp` lists the servers, whether they are ready, and their tools. If a
server can't start, you see why once in the chat. What a local server
writes to stderr goes to a log file (`~/.local/state/inputoutput/mcp/<name>.log`),
not your terminal. Servers are stopped when you quit. OAuth logins (needed
by some hosted servers) aren't supported yet; servers that take a token in
a header work.

### Shell commands

**Your own commands:** a line starting with `!` runs a command and shows
its output, without sending anything to the model. To ask about the
output, mention `@output` in a message: it attaches the last command's
output, like `@path` attaches a file.

```
[local] ❯ !git diff --stat
 src/chat.rs | 42 ++++++++++++++++++++----------------
 1 file changed, 24 insertions(+), 18 deletions(-)
↳ @output sends it with a message

[local] ❯ Write a commit message for @output
Attached output of git diff --stat (2 lines, 98 bytes)
```

The output is shown as it comes; Ctrl+C stops the command. If a command
fails, the line under it shows its exit code (`↳ exit 1 · …`); the model
always gets it with the output. `@output` is the last command's output
until you run another one (`/clear` keeps it); Tab completes it. A file
named `output` is `@./output`. `/save` keeps your message as typed, with
`@output` but not the output.

**Commands the model runs:** with `"shell": true` in the config, models
get a tool to run commands themselves, e.g. to look at files, run tests
or use git. Each command is shown before it runs:

```
[local] ❯ Do the tests pass?
⚙ The model wants to run a command in ~/projects/app:
  cargo test --quiet
? Allow it? ›
❯ Yes
  Always allow "cargo test …" (this session)
  No
⚙ ran cargo test --quiet (exit 0)
Yes, all 52 tests pass.
```

"Always allow" allows commands starting the same way (the program and its
subcommand) until you quit. It isn't offered for commands like `rm`,
`sudo` or `kill`. Commands that should never ask go in the config:

```jsonc
"shell": true,
"allowed_commands": ["git status", "git diff", "git log", "ls"]
```

An entry allows commands that start with it, word by word: `"ls"` allows
`ls -la src` but not `lsblk`. A command with `;`, `&`, `|`, `$`, `<`, `>`,
parentheses or backticks always asks, even if it starts like an allowed
one, so `git status; rm -rf ~` can't slip through.

Commands run in your shell (`$SHELL`) with your aliases, functions and
`PATH`, in the folder you started the app in, so `!ll` works if `ll` is
an alias of yours. Like Claude Code, inputoutput starts your shell once,
when the first command runs, and saves what its startup files (`~/.zshrc`,
`~/.bashrc`) set up to a private temporary file, removed when you quit;
each command loads that file first, so it starts quickly. This works for
zsh and bash; with another shell, or if your startup files fail or take
longer than 10 seconds, commands run with plain `sh` and the app says so
once. An allowed command (`allowed_commands`) runs whatever it means in
your shell: if `ls` is an alias of yours, the alias runs.

Commands get no input (nothing can wait for a key or a password), stderr comes with the
output, and pagers are turned off. A model's command stops after 2 minutes,
and Ctrl+C stops it at once, with everything it started. The model gets
at most 30,000 characters of output: the start and the end. Without a
terminal (piped input), the tool is only offered if `allowed_commands` is
set, and only those commands run. One-shot mode doesn't offer it.

What a command prints goes to the model. With a cloud model, keep
commands away from secrets and data that must stay private.

### Instructions

Each model can have instructions in the config (`system_prompt`, asked in
`/add-model` and `/edit-model`): what it should do and how to answer, sent
before the conversation. `/instructions` changes them for this session
only, without touching the config:

| Command | |
|---|---|
| `/instructions` | Edit them in your editor, starting with the ones in use (see *Writing in your editor* above). |
| `/instructions Answer in haiku.` | Set them directly; works without a terminal too. |
| `/instructions show` | Print the ones in use and where they come from. |
| `/instructions reset` | Go back to each model's own. |

They replace the instructions of every model, so `/model` keeps them (handy
to compare models), and so does `/clear`; they end when you quit. Saving
an empty file means no instructions at all for the session. Your profile is
still added after them. Saved conversations don't include them.

### Your profile

Models don't know who you are or where you live, so they fall back on
American habits: Christmas is on the 25th, distances in miles. A short
profile fixes that. On the first start the app offers to set one up (you
can also decline for good); `/profile` sets it up or changes it any time.
Every question can be left empty:

| Question | Example |
|---|---|
| Your name | Alex |
| Language for answers | Swedish |
| Where you live (country or region) | Sweden |
| Units | metric, US customary, UK imperial, or no preference |
| Anything else | We celebrate Christmas on 24 December. I use 24-hour time. |

What you fill in is added to the instructions of each conversation. A
model that shouldn't get it (say, a cloud service, while your local model
may) can be excluded: answer "no" to *Share your profile* in `/edit-model`,
or set `"share_profile": false` for it. The profile is stored in the config
file:

```jsonc
"profile": {
  "name": "Alex",
  "region": "Sweden",
  "units": "metric",
  "about": "We celebrate Christmas on 24 December."
}
```

The profile doesn't tell a model today's date; the date tool does (see
[Tools](#tools)).

### Input history

Like a shell, inputoutput remembers what you typed, also after you quit:
Up recalls earlier inputs and Ctrl+R searches them. The last 1000 inputs
(`"history_size"` in the config changes that) are kept in `~/.local/state/inputoutput/history` (`$XDG_STATE_HOME` if
set), readable only by you. Only your inputs are stored, not the replies;
API keys typed into `/add-model` never are.

Everything else you type is stored, including text you paste into a
message. `/history off` keeps inputs for the current session only (saved
in the config), `/history clear` deletes what is stored, and `/history`
shows where the file is.

### Long conversations

Every message sends the whole conversation to the model again: models
have no memory of their own between messages. A model can only take in so
much (its *context window*); beyond that, servers drop the oldest messages.
Ollama does that silently, and its default window is small unless you
raise it (`OLLAMA_CONTEXT_LENGTH`).

After the first answer, the prompt shows how full the context is:

```
[local · 3.2k/32k] ❯
```

That is the last request plus its answer (from the server's token counts;
`~` marks an estimate for servers that don't send them), and the model's
limit. The limit isn't part of the OpenAI API, so inputoutput asks the
server the ways common servers answer: Ollama (the loaded model's real
context size), llama.cpp, vLLM, LM Studio, OpenRouter and others. If the
server doesn't say (OpenAI, for example), only the count is shown; set
`"context_window"` for the model to add the limit. When a conversation
passes 80 % and 95 % of the limit, you get a warning:

```
! This conversation uses 27k of 32k tokens. /compact makes room.
```

`/compact` makes room: the model summarises the conversation so far, and
the summary replaces everything except your last 2 messages and their
answers, which stay word for word:

```
[local] ❯ /compact
Summarising 26 messages…

Compacted 26 messages into a summary (about 6.1k → 0.2k tokens).
```

With `/thinking on` you also see the summary itself, dimmed like the
thinking, so you can check what was kept.

`/compact all` summarises everything, including the last 2 exchanges:
useful when a recent answer is the big part, say a long story or a large
piece of code. A few more words tell the model what matters most
(`/compact keep the SQL queries`, `/compact all keep the ending`).

Compacting pays off for long conversations. Below about 500 tokens, the
app says there's too little to compact without asking the model. If you
stop it with Ctrl+C, it fails, or the summary isn't shorter than the
messages, nothing changes. For a new topic, `/clear` is usually the better choice.

### Answer statistics

`/stats on` adds a dimmed line after each answer:

```
452 tokens · 7.5 s · 60 tok/s · first token after 0.4 s
```

That is what the model wrote (thinking included), how long it took to
write it, the speed, and the wait before the first word (reading your
message, maybe loading the model). The token count comes from the server;
servers that don't report it get an estimate, marked with `~`. `/stats off`
hides the line again.

### Saving conversations

Conversations are saved automatically, after each reply, to
`~/.local/share/inputoutput/conversations/`. Each conversation has one file,
named from the date, time and your first message, e.g.
`2026-12-16-1430-is-1001-prime.md`; `/clear` starts a new one. If
`XDG_DATA_HOME` is set, the folder is `$XDG_DATA_HOME/inputoutput/conversations/`
(the [XDG standard](https://specifications.freedesktop.org/basedir-spec/latest/)
for data an app creates; the config folder is only for settings). Only you
can read the files, as they hold everything you wrote. Nothing is saved for
a chat without messages, or when the input is piped in (scripts).

`/autosave off` turns that off (saved in the config); then a conversation
is kept in memory only, until you save it:

- `/save` writes it to the conversations folder (to the same file as
  auto-save, so there are no copies).
- `/save notes.md` writes to that file, relative to the folder you started
  the app in (`~/` works too). Give a folder and the file gets a generated
  name inside it.

`/save notes.md` never replaces an existing file without asking (and with
piped input not at all). The file is Markdown: the first message as title, when it was
saved, then each turn under "You" or the model's name. Your messages are
saved as you typed them: files you attached with `@` were sent to the
model, but their contents aren't copied into the saved file. The thinking
of reasoning models isn't saved either.

To continue a saved conversation:

- `/load` lists your saved conversations, the last changed first, to
  choose one.
- `/load notes.md` loads a file (a path, or a name from the conversations
  folder; `.md` can be left out).
- `inputoutput -c` (or `--continue`) starts the chat with the conversation
  you had last.
- `inputoutput --resume FILE` starts the chat with that file. Terminals
  that bring programs back after a restart use it (see
  [Terminal support](#terminal-support)).

The loaded conversation replaces the current one and goes to the model with
your next message, whichever model is active. Auto-save continues the same
file; a file from outside the conversations folder is never changed (the
continued conversation gets a new file). Files and images you attached
with `@` aren't in the saved file, so attach them again if the model needs
them.
Any Markdown file in the same format can be loaded, so you can also edit a
saved conversation before you continue it.

### Reasoning models

Models like DeepSeek-R1, Qwen3, Gemma 4 or gpt-oss think before they answer.
By default you only see "thinking…" until the answer starts. With
`/thinking on` the app shows the thinking dimmed, with a line at the left,
and the answer below:

```
[deepseek] ❯ Is 1001 prime?
Thinking
│ 1001 = 7 × 143 = 7 × 11 × 13, so it has other divisors.

No. 1001 = 7 × 11 × 13.
```

`/thinking off` hides it again. The choice is saved in the config. Whether
a model thinks at all is often a server setting (for example Ollama's
`think` option).

The thinking is never kept in the conversation: it isn't sent back to the
model, `/copy` copies only the answer, and one-shot mode prints only the
answer. It is recognised whether the server sends it as `reasoning_content`
(DeepSeek, vLLM, llama.cpp), as `reasoning` (OpenRouter, Ollama) or as
`<think>…</think>` at the start of the reply.

### Copying replies

`/copy` asks the terminal to put the text on the clipboard (OSC 52), so it
also works over SSH and in containers. Most modern terminals support this
(kitty, WezTerm, Ghostty, foot, Alacritty, iTerm2, Windows Terminal); some
ask first or have it turned off. Terminal.app on macOS doesn't support it.
Inside tmux, it needs `set -g set-clipboard on`.

## One-shot mode and scripts

Give a question on the command line to get just the answer, without the
banner or prompt, so it can go into files and other tools:

```sh
inputoutput "Name three prime numbers"
inputoutput explain the difference between TCP and UDP   # quotes optional
inputoutput -m local "Translate to Swedish: good morning"
inputoutput "Find the bug in @src/parser.rs"             # @ works here too
```

Text piped in is added below the question:

```sh
git diff | inputoutput "Write a commit message for this change"
cat error.log | inputoutput "What went wrong?" > analysis.md
```

`-m NAME` picks a model from the config for this run only; the config isn't
changed. Errors go to stderr. Exit codes: `0` success, `1` error (e.g. the
server can't be reached), `2` wrong usage (e.g. an unknown model name),
`130` stopped with Ctrl+C. To ask something that starts with `-`, put `--`
before it: `inputoutput -- "-1 mod 3 in Python?"`.

Without a question, piped input is read as a conversation: every line is one
message and the replies go to stdout.

```sh
printf 'Name three prime numbers\nNow three more\n' | inputoutput
```

`/model <name>` works in this mode. Commands that ask questions
(`/add-model`, ...) need a terminal.

## Terminal support

inputoutput runs in any terminal on Linux and macOS. A few things depend on
what the terminal supports:

- **Colours** come from your terminal theme (its 16 colours), so they fit
  light and dark themes. `NO_COLOR=1` turns them off.
- **Symbols** like `╭─╮`, `│`, `•` and `❯` need a font with Unicode
  box-drawing characters, which almost every monospace font has.
- **Italic, strikethrough and dimmed text** show as plain text in
  terminals that don't support them (Terminal.app, for example, has no
  strikethrough). Inside tmux, italics need a `TERM` like `tmux-256color`.
- **Redrawing formatted lines** relies on the app and the terminal agreeing
  on how wide each character is. Some emoji are measured differently, and
  resizing the window while a reply streams in can do the same; both may
  leave a stray line on screen. `/format off` shows replies exactly as they
  arrive.
- **Status in the tab:** the app tells the terminal whether a reply is
  being written, has finished or failed ([OSC 7501](https://www.superlogical.com/rex/docs/build/program-status)),
  with the model's name. Terminals that support it can show this, e.g. in
  the tab or session list, so you see which chat has an answer waiting.
  Others ignore it, and tmux doesn't pass it on. One-shot mode reports
  too, but only when the answer goes to the screen. `"status_reports":
  false` in the config turns it off.
- **Coming back after a restart:** in terminals that support the
  [Program Resume Protocol](https://www.superlogical.com/rex/docs/build/program-resume)
  (OSC 7577), each chat tells the terminal how to bring it back:
  `inputoutput --resume <its conversation file>`, in the same folder.
  When the terminal restarts, e.g. after an update, each pane continues
  its own conversation. This needs auto-save (the conversation must have
  a file). Quitting with `/exit` or Ctrl+D, and `/clear`, take the
  record back. The terminal decides what it runs; Rex only resumes
  programs you trust, with a rule in its config:

  ```lua
  rex.set("resume.trust.inputoutput", {
    command = { "inputoutput", "--resume",
                rex.match.under("~/.local/share/inputoutput/conversations") },
  })
  ```

  `rex.match.under` lets Rex resume only files in the conversations
  folder. Change the path if you set `XDG_DATA_HOME`.
- **Shift+Enter** and **`/copy`** need terminal features described under
  [Keyboard shortcuts](#keyboard-shortcuts) and [Copying replies](#copying-replies).

## Troubleshooting

The app explains failed requests in plain words, for example:

- **could not connect**: the server isn't running or `base_url` is wrong.
- **authentication failed (401)**: the key is missing or wrong. If you use
  `api_key_env`, check that the variable is set in the shell that runs the app.
- **not found (404)**: usually the model ID, or `base_url` is missing its
  `/v1`.
- **the server did not respond within 120 seconds**: the server accepted
  the request but sent nothing for two minutes. Large local models can be
  slow to load the first time; try again.

## Development

```sh
cargo test                                  # unit and mock-server tests
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

Tests never contact a real AI service; they use local mock servers.

GitHub Actions runs these checks on Linux and macOS for every push to `main`
and every pull request.

### Releasing

1. In `CHANGELOG.md`, rename `## [Unreleased]` to the new version and date,
   e.g. `## [0.4.0] - 2026-12-20`, add an empty `## [Unreleased]` above it
   and update the links at the end.
2. Set the same version in `Cargo.toml`, run `cargo build` so `Cargo.lock`
   follows, and commit.
3. Tag and push:
   ```sh
   git tag v0.4.0
   git push origin main v0.4.0
   ```
4. The release workflow checks that the tag matches `Cargo.toml` and that
   `CHANGELOG.md` has a section for it (otherwise it stops before building
   anything), builds the four binaries and publishes them as a GitHub
   release, with that section as the release notes.
5. After publishing, the workflow updates `Formula/inputoutput.rb` in
   [homebrew-tap](https://github.com/andlo779/homebrew-tap) with the new
   version and checksums (`packaging/homebrew-formula.sh`), so
   `brew upgrade` picks up the release. This needs the secret
   `HOMEBREW_TAP_DEPLOY_KEY`: a private SSH key whose public key is a deploy
   key with write access on the tap. If only this job fails, the release is
   already out; fix the cause and re-run the job.

## License

Apache License 2.0, see [LICENSE](LICENSE).
