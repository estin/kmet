---
name: dialog-study
description: Quiz the user with terminal choice questions and flashcards, or use chat if the terminal dialog is unavailable.
---

Ask one question or show one flashcard at a time. Adapt the next item to the user's answer. Never show the right choice before the user answers.

Use Bash to run `kmet dialog` with one JSON request on stdin. Replace the example text with content for the user's topic. Encode it as JSON data and keep the heredoc delimiter quoted.

```sh
kmet dialog <<'JSON'
{"type":"choice","question":"Which planet is closest to the Sun?","options":[{"id":"a","label":"Venus"},{"id":"b","label":"Mercury"}]}
JSON
```

```sh
kmet dialog <<'JSON'
{"type":"flashcard","front":"Which planet is closest to the Sun?","back":"Mercury"}
JSON
```

For `selected`, explain the correct answer. For `rated` with `again`, offer to review the card later. For `cancelled`, stop and ask whether the user wants to continue. If the command cannot open a dialog, present the same question in chat. For a flashcard, wait for the user to ask to see the back before showing it.
