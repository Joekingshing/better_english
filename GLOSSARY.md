# English Agent Coach

A bilingual companion for software engineers who want to read and write in English during daily conversations with terminal-based AI coding agents.

## Language

**Coding Agent**:
A terminal-based conversational AI assistant that the user directs in English for software development work.
_Avoid_: Bot, LLM, backend

**Prompt Draft**:
An unsent message, written in English or mixed Chinese and English, that the user is preparing for a **Coding Agent**.
_Avoid_: Input, query, raw text

**Prompt Coaching**:
Pre-send guidance on a **Prompt Draft** that checks grammar, supplies English equivalents for inline Chinese words or phrases, and proposes an idiomatic technical rewrite.
_Avoid_: Spellcheck, autocomplete, translation

**Selection Lookup**:
A concise Chinese explanation of the English word, phrase, or sentence the user highlights while reading a **Coding Agent** session, shown automatically next to the highlight without taking focus away from the terminal.
_Avoid_: Dictionary, global translator, hover tooltip

**Coach Backend**:
The language-model service that generates **Prompt Coaching** and **Selection Lookup** results independently of the active **Coding Agent** session.
_Avoid_: Agent, coding model, LLM
