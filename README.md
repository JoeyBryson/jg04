# JG04

JG04 is a pre-prototype peer-to-peer messaging application.

## Status

This project is in the pre-prototype phase. Scope, architecture, and implementation details are under active exploration.

## Purpose

The goal is to evaluate core ideas for private, direct messaging before formal product and engineering planning.

## Current Technical Direction

- Networking layer: [Iroh](https://www.iroh.computer/)
- Database: [SQLite](https://www.sqlite.org/)
- UI: [Compose Multiplatform](https://www.jetbrains.com/lp/compose-multiplatform/)
- FFI: [UniFFI](https://mozilla.github.io/uniffi-rs/)

## Target Platforms

- Desktop (JVM)
- Android (mobile)

## How It Works (Current)

JG04 uses a Kotlin UI with a Rust core.

- The Compose Multiplatform app (Android + Desktop JVM) calls into Rust through UniFFI.
- The Rust core initializes networking and persistence, and exposes synchronous FFI methods for actions like chat creation and message send.
- Peer-to-peer transport is handled with Iroh/Iroh Gossip, with chat sessions mapped to topic-based channels.
- SQLite through RusQLite is the runtime source of truth for chats, contacts, messages, and profile state.
- Database writes emit UI events (for chat headers, contacts, and chat data changes), which the Kotlin layer listens to in order to refresh state reactively.

