---
title: Everyday moves
about: Talking to Teumi while it works, asking on the side, and finding old sessions.
art: run2
---
## While it works

You don't have to wait for the end to say something.

| You want to | Do this |
|---|---|
| Correct it now | Type and press Enter. It hears you at its next step |
| Line up the next job | Alt+Enter |
| Stop it | Esc |
| Hold everything, sub-agents too | `/pause`, and again to go on |
| Try the last turn again after a failure | `/retry` |

## When it asks you something

A question with choices comes as a form in place of the message box. Pick with the arrows and Enter, or click, or type an answer of your own. Tab goes to the next set of questions. Nothing is sent before the last step.

## Point at things

- `@` and a few letters finds a file by name. Tab puts it in your message.
- Ctrl+V pastes a picture from your clipboard. Dropping an image file on the window works too.
- The picture shows above the box before you send it, and a long paste shows how it starts. Ctrl+P makes either one large, and Backspace in an empty box takes the picture out.
- `!` runs a command yourself, and Teumi sees what it said: `!git log -3`
- `!!` runs one that Teumi doesn't see.

## Ask on the side

`/btw` answers a question from the conversation without adding to it. You can use it while a job is going.

```text In Teumi
/btw why did we pick the second library?
```

`/subtask` goes further. A copy of Teumi that knows the conversation does a side job in the background and brings back the result.

```text In Teumi
/subtask update the README for the new flag
```

## Say it out loud

F4 listens, and F4 again writes what you said into the message box for you to read before you send it. The words are worked out on your own computer. It takes two small programs and one setup step.

```sh
brew install sox whisper-cpp
```

Then type `/voice setup` in Teumi once.

## Long conversations

Models can only hold so much. When a conversation gets long, Teumi sums up the old part and carries on. `/context` shows what is taking up the space.

- `/context drop` clears out old command output, without asking a model.
- `/compact the date bug` sums up now and keeps the details you name. Of a long paste it keeps the beginning and the end, and Teumi can read the rest in a file.
- `/handoff` starts a fresh session from a summary of this one. Its loop, goal and plan go along.

## Go on in another folder

`/move` takes the chat to another folder, with the whole conversation. Teumi tells the model, so the paths from before don't mislead it.

```text In Teumi
/move ../my-app-fix
```

- A work tree of the same repository gets everything: what you allowed, the plan, the goal and a loop.
- Another project starts like a new chat there. It reads that project's rules, and what you had allowed in this chat and its secrets stay behind.
- `/move -` goes back, and `/move` alone says where the chat is.

## The side panel

{{shot:panel}}

In a window at least 110 columns wide, a panel shows the plan, the steps, the sub-agents, the changed files and how full the conversation is. `/panel off` hides it, and `/panel on` brings it back.

## Find it again

Every session is saved on your computer. `/sessions` lists them, `/rename` gives one a name, and `/pin` keeps it at the top.

```sh
teumi --resume
teumi sessions list
teumi sessions export <id>
```

You can have as many Teumi windows open as you like, in one folder or several. Each has its own session.
