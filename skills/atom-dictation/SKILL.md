---
name: atom-dictation
description: Set up or fix dictation (ctrl+t): microphone, local speech model, wrong words.
---

# Good dictation

Do the setup yourself, start to finish. The user only speaks a sentence at the end. Work in this order: a bad microphone ruins every model.

## 1. Look

In one round:

- the settings: only the `stt_*` keys of `~/.config/atom/config.json` (the file holds secrets, never print it whole),
- the microphones: `pactl get-default-source` and `pactl list short sources` (macOS: `system_profiler SPAudioDataType`),
- the machine: `nvidia-smi` or `vulkaninfo --summary`, free memory and disk,
- what runs already: `systemctl --user status atom-dictation`, `curl -s localhost:8178/health`.

## 2. Microphone

The usual reason for bad dictation: the system's default is a webcam or a monitor while a headset is plugged in. Choose headset, then USB microphone, then laptop, then webcam. Leave the system's default alone; other programs use it. Set `stt_mic` to a distinctive part of the name in `pactl list short sources`, e.g. `"HyperX"`.

Without `pactl`, `stt_mic` is handed to the recorder as it is: an ALSA device such as `plughw:1,0`, or a macOS device name.

Check that it hears something: record three seconds with `parecord --device=NAME --raw --format=s16le --rate=16000 --channels=1` to a file in the scratchpad while the user speaks, look at the peak, and delete the file. Tell them before you record.

## 3. Model

Default to **Qwen3-ASR-1.7B** on llama.cpp. It takes the names atom sends along (files, symbols, libraries), so it spells them right, and answers in well under a second on a GPU. It needs 2.5 GB of disk and of video memory.

| Machine | Model (GGUF, from `ggml-org` on Hugging Face) |
|---|---|
| a GPU with 4 GB or more free, or Apple silicon | `Qwen3-ASR-1.7B-GGUF`, Q8_0 |
| less, or only a CPU | `Qwen3-ASR-0.6B-GGUF`, Q8_0 |

Others can score better on public tests (Cohere Transcribe 2, Parakeet), but they don't take names, and in code names are what goes wrong. If the user speaks a language Qwen3-ASR doesn't know, use whisper.cpp with `large-v3`; its server works too (`http://localhost:PORT/inference`).

## 4. Install

No root needed. Everything goes to `~/.local/share/atom/dictation`:

```sh
D=~/.local/share/atom/dictation; mkdir -p "$D/models" && cd "$D"
TAG=$(curl -sfL https://github.com/ggml-org/llama.cpp/releases/latest/download/nightly-tag.txt | tr -d '[:space:]')
# Vulkan runs on NVIDIA, AMD and Intel. CPU only: ubuntu-x64. Mac: macos-arm64.
curl -sfL "https://github.com/ggml-org/llama.cpp/releases/download/$TAG/llama-$TAG-bin-ubuntu-vulkan-x64.tar.gz" | tar xz
ln -sfn "llama-$TAG" llama
M=https://huggingface.co/ggml-org/Qwen3-ASR-1.7B-GGUF/resolve/main
curl -fL --remote-name-all --output-dir models "$M/Qwen3-ASR-1.7B-Q8_0.gguf" "$M/mmproj-Qwen3-ASR-1.7B-Q8_0.gguf"
llama/llama-server --list-devices
```

The download takes minutes: run it in the background. If the file names changed, list them with `https://huggingface.co/api/models/ggml-org/Qwen3-ASR-1.7B-GGUF/tree/main`.

Then a service, so it's there after a restart. `~/.config/systemd/user/atom-dictation.service`:

```ini
[Unit]
Description=Speech to text for atom

[Service]
WorkingDirectory=%h/.local/share/atom/dictation
ExecStart=%h/.local/share/atom/dictation/llama/llama-server -m models/Qwen3-ASR-1.7B-Q8_0.gguf --mmproj models/mmproj-Qwen3-ASR-1.7B-Q8_0.gguf --host 127.0.0.1 --port 8178 -ngl 99 -c 8192 -np 1 --sleep-idle-seconds 900
Restart=on-failure

[Install]
WantedBy=default.target
```

`systemctl --user daemon-reload && systemctl --user enable --now atom-dictation`. On a Mac write a LaunchAgent with the same command. Keep it on 127.0.0.1: it has no password.

`--sleep-idle-seconds` frees the video memory after 15 minutes without dictation; the next use then takes a few seconds longer. Leave it out if the memory is never needed.

## 5. Settings

In `config.json`, leaving every other key as it is:

```json
"stt_url": "http://127.0.0.1:8178/v1", "stt_mic": "HyperX"
```

Remove a `stt_model` or `stt_key` left from another service. Leave `stt_context` on: with a local server nothing leaves the machine. Dictation reads these keys at every use, so no restart is needed.

## 6. Check

1. Send a short recording to the server, or make one with `espeak-ng -w`: `curl -s localhost:8178/v1/audio/transcriptions -F file=@x.wav -F model=x -F prompt="Names: parse_args."`. Time a second run; the first loads the model.
2. Ask the user to press ctrl+t and say a sentence with a file name in it.

Report the microphone, the model, how long a sentence takes, and how to undo it: remove the `stt_*` keys, `systemctl --user disable --now atom-dictation`, delete the folder.

## When it's still wrong

- Words missing at the start or end: they speak before the bar moves or stop too soon.
- Everything garbled: wrong microphone, or its volume (`pactl get-source-volume NAME`).
- Only names wrong: `stt_context` is off, or the name hasn't come up in the session yet.
- Slow every time: it runs on the CPU. Look for the GPU in `journalctl --user -u atom-dictation`.
- Without a server of its own atom uses a Groq or Mistral key, then the Google login. It never uses OpenAI or ChatGPT.
