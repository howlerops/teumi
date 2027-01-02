---
title: Models and keys
about: Connect a provider, choose a model, or run one on your own computer.
art: sit
---
## Save a key

```sh
teumi auth add
```

It lists the providers, and you paste a key. In the app, `/auth` does the same. Keys are kept in `~/.config/teumi/env`, which only you can read. Typed keys aren't shown on the screen.

To save one without the questions, leave the key off and Teumi asks for it, or pipe it in so it never lands in your shell history.

```sh
teumi auth set anthropic
teumi auth status
```

## A second account for when the first runs out

Two ChatGPT plans, or two keys at one provider? Save both. Teumi uses the first, and when that one hits its limit the second goes on in the middle of the job. The chat says so.

```sh
teumi auth login --provider chatgpt
teumi auth login --provider chatgpt --backup
teumi auth status
```

For a key it's `teumi auth set openai-compat --backup`. In the app, open `/auth`, choose the provider and press `b`.

To change which one goes first, press Enter on it there, or run `teumi auth first chatgpt 2`. Once its limit is over, the first one is used again from your next message on.

Teumi never goes from a subscription to an API key by itself, because a key costs money. Claude has one subscription sign-in.

## Providers

| Provider | Variable for the key | Notes |
|---|---|---|
| Anthropic | `ANTHROPIC_API_KEY` | The default provider |
| OpenAI, and anything that speaks its language | `OPENAI_API_KEY` | Set `OPENAI_BASE_URL` for others |
| Z.ai | `ZAI_API_KEY` | Coding Plan keys need their own `ZAI_BASE_URL` |
| OpenRouter | `OPENROUTER_API_KEY` | |
| Google | `GEMINI_API_KEY` | |
| Groq | `GROQ_API_KEY` | |
| Cerebras | `CEREBRAS_API_KEY` | |
| Mistral | `MISTRAL_API_KEY` | |
| NVIDIA | `NVIDIA_API_KEY` | |

## A model on your own computer

Point Teumi at any server that speaks OpenAI's language. With an address of your own, no key is needed. This is Ollama:

```sh
export OPENAI_BASE_URL=http://localhost:11434/v1
teumi "summarize this folder" --provider openai-compat --model llama3.1
```

## Choose a model

- **For this session:** `/model` opens the list. `/model opus` picks the newest Opus, and any other part of a name works too. Alt+P opens the list as well.
- **For every new session:** press Shift+S on a model in that list.
- **For one job:** `teumi --model claude-haiku-5-5 "..."`

The list stays current by itself. Once a day, in the background, Teumi asks the providers you have an API key for what's new, so a model that came out this morning can be picked without a new Teumi. A sign-in with ChatGPT or Claude gets its new models with the next version.

If your saved model is retired by its provider, Teumi uses the one that replaced it, and the bar shows its name.

A model you chose is never quietly swapped for another. If its key is refused, the job stops and says so.

## Think harder, or less

`/effort` sets how much the model thinks: `low`, `medium`, `high`, `xhigh` or `max`. Higher takes longer and costs more. `/effort off` goes back to the provider's own setting.

> fox: If you don't choose a model, and you have keys for a strong one and a cheap one, I work as a pair: the strong one leads and the cheap one does the dull parts. See [Working in a pack](@packs).
