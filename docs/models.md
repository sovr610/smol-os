# Local models

TermOS finds models on the Hugging Face Hub, tells you before downloading
whether one fits your machine, downloads it into the same cache Python's
`huggingface_hub` uses, and serves everything you downloaded on one
OpenAI-compatible endpoint. Agents use it as their `local` provider; any
other tool that speaks the OpenAI API can use it too.

- **Chat models** are GGUF files run by [llama.cpp](https://github.com/ggml-org/llama.cpp)'s
  `llama-server`, on the CPU or a GPU (Metal, Vulkan, CUDA, ROCm).
- **Embedding models** (sentence-transformers MiniLM, BGE, E5 and other
  BERT-family models) run inside TermOS with [candle](https://github.com/huggingface/candle),
  on the CPU, with nothing to install.
- **Anything else** (vLLM, transformers, a TPU VM) runs as a server you
  configure, which TermOS starts and stops the same way.

## Quick start

In a window: [AI: get started](ai-start.md#a-model-on-this-computer) finds models
that fit your computer, downloads one and opens the agent with it. In a shell:

```sh
termos model recommend                  # what this machine can run
termos model search qwen                # GGUF models on the Hub
termos model info Qwen/Qwen3-4B-GGUF    # each file, and how it would fit
termos model pull Qwen/Qwen3-4B-GGUF    # the best file that fits
termos agent ask "What does this folder hold?"
```

That is all: a downloaded chat model is there as the provider `local`, for
agent windows (`C-b a`) and `termos agent ask`, without any setting. A provider
you configured is still the one that is used without a question; choose the
other with `--provider local` or in a profile. `termos agent models local`
lists what it offers.

Configure the provider yourself to give it another name, prices or a server of
its own ([agents.md](agents.md)); then nothing is added:

```toml
[agents.providers.local]
kind = "local"
```

The [harness](harness.md) uses only providers you configured.

The first request starts the model router in the background, and the first
chat with a GGUF model installs llama.cpp for this machine (through
[mise](languages.md), once). Both are then reused.

## Codex on a local model

Codex CLI can work with a model on this computer: its window, its sandbox and
its conversations, without an account, and nothing you write goes to a company.

- **◆ Menu → AI agents → Codex on a local model**, or "Codex CLI on a model on
  this computer" in the palette (`agent.codex-local`). With one model it opens
  at once. With several, or none, [the page](ai-start.md#a-model-on-this-computer)
  opens where you choose one or get one.
- In a shell:

  ```sh
  termos agent external codex --local                        # the only model
  termos agent external codex --local Qwen/Qwen3-4B-GGUF     # this one
  termos agent external codex --local exec "fix the test"    # Codex's own commands
  ```

A session that comes back opens Codex with the same model and conversation.
`/model` in Codex shows the other downloaded models it can work with.

**What it needs:** Codex 0.180 or newer, a model that was made to use tools, and
16K of context, better 32K. With less it is not started, and the window says
why.

**What to expect:**

- **It is slow without a graphics card.** Codex's first question is long. In our
  trial on four CPU cores the first answer took about three minutes, the next ones
  much less. TermOS's own agent (`C-b a`) began after one.
- **TermOS's own agent solves more in the same time.** Of 24 runs of small tasks,
  with nine minutes for each, Codex solved 16 and TermOS's agent 23 with the same
  model. What Codex did not solve ran out of time. Take it for its window, not for
  better answers.
- **TermOS gives Codex short instructions** in place of its own long ones. It solved
  as many tasks with either (21 of 32), and the first answer came in half the time.
- Codex may think for long before it says a word. `Esc` stops it.
- At the first start Codex asks two things: whether you trust the folder, and
  whether you trust TermOS's hooks, which mark the window that needs you.
- When a conversation gets long, Codex sums it up by itself, at three quarters of
  the context. A small model can fail to come to an end there. The window says so:
  start a new conversation then.
- Small models are easier to mislead, by a file or a web page that gives them
  orders. TermOS's own agent takes some of that apart before the model reads it;
  Codex does not. Keep Codex's sandbox on, and read what it asks you.

**Its settings are its own,** in `<data>/accounts/codex-local/home`
(`~/.local/share/termos/…` on Linux). TermOS makes the folder once; from then on
its `config.toml` is yours. Your usual Codex (`~/.codex`) is not touched and not
used: your MCP servers and plugins would fill a small model's context before the
first word, and conversations with a local model would stand among the others,
where Codex cannot open them. Arguments that you gave Codex in
`[agents.external.codex]` do not count here either. Two things are shared:

- `AGENTS.md`, what you tell Codex everywhere, is linked from `~/.codex` (on
  Windows without Developer Mode it is a copy, made once). A file of your own in
  the folder takes its place;
- skills in `~/.agents/skills`.

To start over, or to be rid of it, close its windows and delete that folder, with its
conversations. The next start makes it anew.

It does not start with `sandbox = true` and `network = false` in
`[agents.external.codex]`: without a network it cannot reach the model either. With
`network = "ask"` it reaches the model, and [asks you](agents.md#a-window-that-asks-before-a-new-address)
for everything else.

TermOS's [MCP server](agents.md#termoss-mcp-server) is there with five of its
tools (`enabled_tools` in that `config.toml`): each tool is more to read before
the first word. Codex gets a short text on how to work, in place of its own long
one.

**No account belongs to it.** It is in no list of accounts, its use is not
counted, and its conversations do not go on as those of an account, nor the other
way round. "What they did each day" shows them, as `local model`.

**What still leaves the computer.** The model answers here, and TermOS switches
off Codex's statistics, its look for updates, its question to OpenAI which new
features to switch on, its plugins and its web search (in that `config.toml`).
Codex 0.180 has no switch for one thing: at each start it fetches short
announcements from GitHub (`raw.githubusercontent.com`). None of your words are
in that. Commands that Codex runs with your permission can use the network as
always.

The [harness](harness.md) does not use it.

## Finding and downloading models

| Command | What it does |
| --- | --- |
| `termos model search QUERY [--all] [--limit N]` | Search the Hub, most downloaded first. GGUF repositories only, unless `--all`. |
| `termos model info REPO[:FILE]` | A repository's files, the estimate for each on this machine, and the model's shape (read from the GGUF header with a few small range requests). Nothing is downloaded. |
| `termos model pull REPO[:FILE] [--revision REV] [-y]` | Download a model. Shows the estimate and asks first. |
| `termos model list` | Downloaded models, with the ids the router serves them as. |
| `termos model rm REPO[:FILE]` | Remove a repository, or one file of it. |
| `termos model gc [--max SIZE]` | Remove interrupted downloads, files nothing uses any more and, over the size limit, the least recently used models. |
| `termos model recommend [QUERY]` | This machine's CPU, memory, GPUs and accelerators, how big a model fits, and with a query the Hub's matching models with the file that fits best. |

`REPO` is `org/name`. To choose a file, add it after a colon: a quantization
(`Qwen/Qwen3-4B-GGUF:q8_0`) or a path (`ggml-org/models:tinyllamas/stories260K.gguf`).
Without one, `pull` takes a file that leaves room for agent work, with the best
placement (all on the GPU, then split, then CPU) and, among those, the largest:
more bits keep more quality. Models split into parts (`-00001-of-00003.gguf`) are downloaded
whole.

Downloads **resume**: run the same command again after an interruption and it
continues where it stopped. A file is downloaded by one window or command at a
time; a second one says so and ends. Each file is checked against the Hub's
SHA-256 (or git checksum, for small files) and deleted if it does not match. A
pull pins the commit the revision pointed to, so a branch that moves meanwhile
never mixes files.

**Gated and private models** need a Hugging Face token. Store it once and
point the config at it:

```sh
termos secret set huggingface
```

```toml
[models]
token = "keyring:huggingface"
```

`HF_TOKEN` works too. The token is sent only to the Hub.

### The cache

Models go where `huggingface_hub` puts them, so Python tools and TermOS share
downloads: `[models] cache`, else `$HF_HUB_CACHE`, else `$HF_HOME/hub`, else
`~/.cache/huggingface/hub`. `HF_ENDPOINT` points TermOS at a mirror.

`[models] cache-limit = "100G"` is the size `termos model gc` keeps the cache
under. TermOS never deletes models on its own.

## How long a conversation can be

The context is what a model can have in mind at once: the instructions, the
files it read, the output of commands and its answers, counted in tokens (a
page of code is about 1,000). It costs memory, so TermOS chooses it:

- **`[models] context = "auto"`** (the default) takes 64K, 32K, 16K, 8K or 4K
  tokens: the most that fits, and never more than the model can. If at least
  32K fit wholly on the GPU, those are taken; else what fits with system
  memory. On the CPU alone it takes 32K at most: a CPU needs minutes to read
  more.
- **A number** is kept, whether it fits or not (up to the model's own limit).
  `termos model info` says when it does not fit. A router that runs already
  takes a new number after `termos models stop`.

**Below 16K a model is too short for agent work:** the instructions, the tools
and one file fill it. TermOS leaves out
[old results of tools](agents.md#when-a-conversation-gets-long) so that a
conversation goes on, but the model then has to read files again and again.
`termos model info`, `termos models status` and the agent
window say so, and why: the model can do no more, your number says so, or the
free memory does not allow it. Then a smaller quantization or a smaller model
gives more. So does closing something: the model starts again with more at its
next question.

The agent window also says when a model **was not made to use tools** (its chat
template has none): it can talk, but hardly read or change files.

The memory that is free is read before each start. If a model does not get its
memory all the same, TermOS tries the next smaller context, down to 8K, and says
so in the log and in `termos models status`. A number of your own is not
changed; the error says what would fit. With `"auto"`, a model that is larger
than all the memory of the machine is not started: it would read itself from
the disk for every word.

## How the estimate works

Before any download, and before each start, TermOS adds up:

- **the weights:** the file sizes. Some models have a table of embeddings of
  more than 4 GiB, which llama.cpp leaves on the disk and reads as needed: it
  is not counted;
- **the conversation:** for each token and each layer that sees the whole
  context, KV heads × (key + value size) × 2 bytes, from the GGUF header.
  Many models need much less: layers with a sliding window keep only the
  window, recurrent layers (hybrid models) a state of a fixed size, and some
  layers share another's;
- **earlier conversations:** what llama-server keeps in system memory to go
  back to, 512 MiB (a conversation that takes more is read again), and up to
  about as much again for hybrid and windowed models. TermOS sets both limits;
  llama-server's own are several GiB;
- **overhead:** 256 MiB plus 5% of the weights, and 64 MiB for 32K of context.

It compares the total with what is free: plus 10% for RAM, and with at least
1 GiB left on a GPU, as llama.cpp leaves it. A model then runs **on the GPU**,
**split** (llama.cpp places the layers), **on the CPU**, or **does not fit**.

- **Several GPUs** count together when they are NVIDIA's or the same model.
- **On Apple Silicon** and other unified-memory machines the GPU uses system
  memory, up to two thirds of it.
- **In a container,** or under a systemd limit, its limit counts, not the
  machine's memory.

Which layers a model has is in its file only in part; the rest are rules in
llama.cpp, which TermOS follows for the common families. For one it does not
know, it counts every layer in full and says "a cautious count": such a model
may get a shorter context than it could have. Set a number then.

A rule of thumb: Q4_K_M files take about 0.6 GB per billion parameters, Q8_0
about 1.1 GB.

## The model router

```sh
termos models serve [--port N] [--socket PATH]   # in the foreground
termos models status                              # address, models, what is loaded
termos models stop                                # stop it and every model
termos models setup                               # install llama.cpp now
```

The router listens on `127.0.0.1` (a free port unless `--port` or
`[models] port` says otherwise) and, with `--socket`, on a Unix socket too. It
speaks the OpenAI API:

| Endpoint | |
| --- | --- |
| `GET /v1/models` | the downloaded chat models, each with `context_length` (what it has, or would get now) and `termos` (`loaded`, `loading`, `kind`, `size`, `tools`, `estimate`, `note`); `?all=true` adds embedding models and downloads that are not complete |
| `POST /v1/chat/completions` | streamed (`"stream": true`) or not |
| `POST /v1/chat/completions/input_tokens` | how many tokens a chat is, without an answer |
| `POST /v1/completions` | |
| `POST /v1/responses` | OpenAI's newer API, as Codex CLI speaks it, streamed or not ([below](#v1responses)) |
| `POST /v1/embeddings` | embedding models |
| `GET /health` | no token needed |

Every other request needs the router's token as `Authorization: Bearer …`.
The token changes each time the router starts. The router writes its address
and token to `models.json` in TermOS's runtime folder (`$XDG_RUNTIME_DIR/termos/`
on Linux), readable only by you, and removes it when it stops. Agents read it
from there; so can your scripts:

```sh
f="$XDG_RUNTIME_DIR/termos/models.json"
url=$(jq -r .url "$f"); token=$(jq -r .token "$f")
curl "$url/chat/completions" -H "authorization: Bearer $token" \
  -H 'content-type: application/json' \
  -d '{"model": "Qwen/Qwen3-4B-GGUF", "messages": [{"role": "user", "content": "Hi"}]}'
```

**Model ids** are the repository when it holds one model, and
`repository:quantization` (lowercase) or `repository:path` when it holds
several. `termos model list` shows them.

**Models start on their first request** and stay loaded until they are removed
or make room. One whose server ended by itself is started again. Loading goes on when
the request that began it is gone. While a model loads or reads a long prompt, a
streamed request gets comment lines (`: waiting for the model`), so that clients
do not give up; what fails after that comes as an `error` event in the stream.
A start that would fail again answers 422, which clients do not repeat.

### `/v1/responses`

llama.cpp speaks this API too, but not all that Codex says in it. TermOS
translates, both ways, and leaves the rest of a request and of an answer as it
is:

- the instructions become one text at the start; a later note of the program,
  and what it passes on as the output of a tool that nobody called, become marked
  messages;
- the tools of an MCP server get plain names (`mcp__termos__read_pane`), and
  their own ones back in the answer. Tools that only OpenAI's servers can run are
  left out, and the router's log says so;
- while the model loads or thinks there are `response.in_progress` events;
- an answer that stops because the context is full is an error
  (`context_length_exceeded`), also in the middle;
- errors have codes that Codex knows. What would fail again is a 400
  (`invalid_prompt`), so that nobody loads a model five times for it.

Not known: `previous_response_id`, `custom` tools, files, and items that only
OpenAI's servers make. An unknown item is refused by its name.

### Memory and turns

When loading a model would pass the memory budget (`[models] memory-budget`, by
default 90% of RAM plus GPU memory), the least recently used ones are stopped
first. One that is answering is waited for, so two windows with two models that
do not fit together take turns. An idle one that keeps the new one below 16K of
context is stopped, too.

Each model has one conversation at a time with all of its context; a second
window waits its turn. Each GGUF model gets its own `llama-server` on a local
port, with its own key passed in its environment (not on its command line,
where other users could read it); the router refuses to use a llama-server that
does not check it.

## llama.cpp

TermOS uses llama.cpp's official binaries for your machine, installed by
mise on first use, which checks them against the SHA-256 sums GitHub has for
them. It installs `b13171`, the newest build with a file for every system in the
table (later ones have none for Macs with an Intel processor);
`[models] llama-cpp-version = "b…"` picks another of llama.cpp's
[nightly builds](https://github.com/ggml-org/llama.cpp/releases) (its `v1.x`
releases carry no binaries of their own). They go to
`~/.local/share/termos/models/llama.cpp/`, a folder for each build.

| `[models] llama-cpp` | Used when (`auto`) | Release builds exist for |
| --- | --- | --- |
| `metal` | Apple Silicon | macOS arm64 |
| `vulkan` | a GPU and the Vulkan loader are present (not a Raspberry Pi) | Linux and Windows, x86_64/arm64 |
| `cpu` | otherwise | every platform |
| `cuda` | never automatically | Linux x86_64 (CUDA 12) and arm64 (CUDA 13), Windows x86_64 (CUDA 12) |
| `rocm` | never automatically | Linux and Windows x86_64 (ROCm 10) |

Vulkan runs on the NVIDIA and AMD drivers alone, so it is what `auto` picks
for a GPU. The CUDA build comes with CUDA's own libraries (a large download);
it needs a driver for that version, and on Linux Ubuntu 24.04 or a system as
new. The ROCm build needs ROCm installed. A llama-server you built yourself is
used with:

```toml
[models]
llama-server = "/opt/llama.cpp/build/bin/llama-server"   # e.g. built with -DGGML_CUDA=ON
```

It is taken to use the GPU that is there; `llama-cpp = "cpu"` says that it does
not. It must be recent enough to know `--cache-ram`, `--ctx-checkpoints` and,
for models with a table that stays on the disk, `--lazy-mode`.

`TERMOS_LLAMA_SERVER` does the same for one run.

## Embedding models

A repository with `config.json` and `.safetensors` weights is served as an
embedding model with candle: BERT-family models such as
`sentence-transformers/all-MiniLM-L6-v2`, `BAAI/bge-small-en-v1.5` or
`intfloat/e5-small-v2`. Vectors are mean-pooled over the tokens and
normalized, as sentence-transformers does. Only the files candle needs are
downloaded (not the ONNX, OpenVINO or PyTorch copies).

```sh
termos model pull sentence-transformers/all-MiniLM-L6-v2
curl "$url/embeddings" -H "authorization: Bearer $token" -H 'content-type: application/json' \
  -d '{"model": "sentence-transformers/all-MiniLM-L6-v2", "input": ["hello", "world"]}'
```

## Other servers: vLLM, transformers, TPUs

For a big NVIDIA or AMD GPU, vLLM serves many requests faster than llama.cpp.
TermOS can set it up in a Python environment of its own (with
[uv](https://docs.astral.sh/uv/), through mise) and print the config to add:

```sh
termos models sidecar vllm --model Qwen/Qwen3-8B
```

Any OpenAI-compatible server can be configured the same way:

```toml
[models.servers.vllm]
command = ["/home/me/.local/share/termos/models/sidecar/vllm/bin/vllm", "serve", "{model}",
           "--host", "127.0.0.1", "--port", "{port}", "--served-model-name", "{repo}"]
env = { VLLM_API_KEY = "{token}" }
models = ["Qwen/Qwen3-8B"]     # repositories it serves (pull them first)
start-timeout = 900            # seconds to wait for it to answer
```

In `command` and `env`: `{model}` is the downloaded snapshot's folder,
`{repo}` the repository, `{port}` a free port, `{token}` a key the router
sends it, and `{cache}` the cache folder. `HF_HUB_CACHE` is set to the cache
and `HF_HUB_OFFLINE=1`, so the server uses what TermOS downloaded.

## Accelerators, and what they cannot do

| Hardware | What runs | Limits |
| --- | --- | --- |
| NVIDIA GPU | llama.cpp (Vulkan, or CUDA by hand); the vLLM sidecar | Free VRAM is read through NVML, else `nvidia-smi`. |
| AMD GPU | llama.cpp (Vulkan, or ROCm by hand); vLLM's ROCm build as a configured server | Free VRAM is read from sysfs. The sidecar command installs vLLM's CUDA build. |
| Intel / other GPUs | llama.cpp's Vulkan build | Free memory is often unknown: TermOS then plans for the CPU. |
| Apple Silicon | llama.cpp with Metal | Unified memory: the GPU shares RAM. |
| Raspberry Pi 5 / 4 | llama.cpp on the CPU | Small models only: up to ~3B parameters at Q4 on 8 GB. The Pi's GPU is not used. |
| Coral Edge TPU (USB or PCIe) | **No language models.** | It runs only small int8 TensorFlow Lite models compiled for it (image and audio classifiers), through Google's own runtime. TermOS detects it and says so. |
| Hailo-8 / 8L | **No language models.** | They run compiled HEF models, mostly vision, through Hailo's own runtime. |
| Hailo-10H | not through TermOS's router | It runs some small language models through Hailo's own GenAI software, which TermOS does not integrate. If that software serves an OpenAI-compatible API, add it as an `openai-compatible` agent provider. |
| Cloud TPU (on a TPU VM) | the vLLM sidecar, with vLLM's TPU support | llama.cpp does not use TPUs, and TPUs exist only on Google Cloud TPU VMs. |

`termos model recommend` lists what it found and these notes for it;
`termos debug hw` shows the raw readings.

## Configuration

```toml
[models]
context = "auto"         # tokens a conversation can have: what fits, or a number
llama-cpp = "auto"       # auto | cpu | vulkan | cuda | rocm | metal
port = 0                 # the router's port; 0 picks a free one
# cache = "~/.cache/huggingface/hub"
# cache-limit = "100G"
# token = "keyring:huggingface"
# llama-server = "/path/to/llama-server"
# memory-budget = "24G"
```

Sizes take `K`, `M`, `G` and `T` (powers of 1024) or a number of bytes.

## Troubleshooting

- **The router's log** is `models.log.<date>` in TermOS's log folder
  (`~/.local/state/termos/log/` on Linux). A backend that fails to start has
  its last lines in the error the request gets. With `TERMOS_LOG=debug` the log
  has all that llama-server says.
- **"too short for agent work", or "not enough memory":** see
  [how long a conversation can be](#how-long-a-conversation-can-be).
- **"… is not complete"**: a part of a split model is missing. The message has
  the command that fetches the rest.
- **Codex says "stream disconnected" and asks again:** the model router ended,
  or the model did. The next question starts them again; the router's log says
  why.
- **"llama.cpp publishes no … build"**: pick another `llama-cpp` build, or set
  `llama-server`.
- **A gated model** answers 401/403: accept its license on the Hub, then set
  the token as above.
- **Two routers?** `termos models status` shows the one agents use (the
  newest endpoint file).
