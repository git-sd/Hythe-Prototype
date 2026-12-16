# Replicating Zed's Delta thread view in Hythe, for free

The screenshot is **Delta**, Zed's multiplayer agent environment (private beta Aug 2026, public beta Sep 2026,
free during beta, paid plans later). Sources: zed.dev/blog/introducing-delta and The New Stack's Sep 16 2026 write-up.

## 1. What the screen does

| Piece in the screenshot | What it is in Delta |
|---|---|
| Header: thread title, three avatars, eye icon, branch-split icon, **Share** | A thread is private until shared. Sharing invites people (or sends a link); they join as full participants. Eye = follow a participant. |
| Agent message with a purple-underlined phrase | A comment is attached to the exact words it is about. The phrase stays highlighted for everyone. |
| "1 comment" fold under the message, then a quote card with the reply | Comments are threaded under their anchor and can be collapsed. Anything can be commented on: a message, a plan step, a thinking block, a diff line. |
| "Edit crates/sum_tree/src/lib.rs" card with green added lines | Agent file edits render as inline diff cards inside the conversation. |
| Two avatars on a user message | Several people can write or co-edit one prompt. |
| Footer: `delta / main +6 −4`, sync icon | Branch and uncommitted-change counts; sync state of the shared thread. |
| Footer: `High`, `Fable 5` | Reasoning-effort picker and model picker, per thread. |
| Not visible but central | **DeltaDB**: conversation and the worktree replicate in real time between commits. Git stays the source of truth, and teammates not on Delta just see a normal repo. Also: review threads, cloud runners, a browser (WASM) viewer, and live sync of a Claude Code terminal session into a thread. |

Core idea: the **thread** is the unit of work, not the commit or the PR. Review happens where the work happened, so comments never go stale.

## 2. What Hythe already has

- Claude threads: `src/ai.rs` runs the `claude` CLI (`-p`, session resume, `acceptEdits`), and edits land in Changes.
- Comments on a quoted phrase with highlighting: `src/chat.rs` (`quote`, `reply_to`, collapsible comments).
- Edit cards for code blocks and expandable diff context.
- Git-native storage: chat lives on an orphan branch `hythe-chat`, one unique file per message, so merges are a union. `crates/hythe-git/src/chat.rs`.
- Live co-editing: `hythe-relay` (WebSocket relay, yrs CRDT, cursors, presence).
- Remote awareness: the 15-second fetch and the "update" strip (`src/upstream.rs`).
- Footer with repo, branch and +/- counts; avatars; Zed-style theme.

So roughly 60% of the surface exists. What's missing is the **shared thread model**, anchored comments beyond one phrase, worktree sync, and the pickers.

## 3. Free stack

| Need | Free option |
|---|---|
| Source of truth, invites, auth | GitHub free repo. Repo collaborators = thread access (Delta lists this same idea on its roadmap). |
| Thread storage and history | Git itself, in a dedicated branch or ref namespace (no server, no database). |
| Live sync | Your own `hythe-relay` on localhost, or exposed with a free tunnel (Cloudflare Tunnel, or `ssh -R`), or a free-tier VM. |
| The agent | Whatever CLI you already run via `HYTHE_AGENT_CMD`. Claude Code uses your own subscription; for truly free, point it at a local model CLI (e.g. Ollama-based). The agent is the one part that isn't free by default. |
| Browser viewer | Export a thread to static HTML/Markdown and host on GitHub Pages. Skip WASM. |

## 4. Workflow, phase by phase

Each phase is shippable alone and has a pass/fail check.

### Phase 1: Thread = append-only event log (foundation)
- Store each thread as a directory on an orphan branch `hythe-threads`: `threads/<thread-id>/<ts>-<author>-<rand>.json`, one event per file. Unique names mean merges are a union (same trick as chat).
- Event kinds: `message{role,author,body}`, `agent_edit{file,diff}`, `comment{target_event,quote,start,end,ctx_before,ctx_after,body}`, `resolve{comment}`, `rename{title}`, `settings{model,effort}`, `join{author}`, `delete{target}` (a tombstone, never a history rewrite).
- Move the current Claude thread and the team chat onto this model, so both are threads. This also gives delete (tombstone) and archive (a `archive` event or local flag).
- Private by default: unshared threads live only in a local ref (`refs/hythe/local/threads`). Share = copy into `hythe-threads` and push.
- Check: two clones post concurrently, fetch, and both show identical ordered threads; delete hides a message on both.

### Phase 2: Live participants over the relay
- One relay room per thread (`thread/<id>`). The owner's machine runs the agent and broadcasts streamed tokens as events; participants render them live and persist the final events to git (debounced).
- Presence: avatars in the header from the relay's peer list; eye = follow that person's scroll and selection (the relay already carries cursors).
- Prompt co-editing: the composer is a CRDT doc (`SharedDoc`) like a file.
- Auth: the relay has none today. Add a per-thread token signed by the owner, shared in the invite, or verify GitHub identity before joining.
- Check: two Hythe instances open the same thread, one types a prompt, the other sees keystrokes and the streamed reply.

### Phase 3: Anchored comments on anything
- Generalise today's phrase quote to `(event id, char range, before/after context)`. Re-anchor by context if text changed (usually it can't, since events are immutable).
- Targets: message text, thinking blocks, plan steps, and diff lines (`file, line, blob hash`).
- UI: purple highlight (exists), "N comments" fold (exists), a comment card with replies, resolve/unresolve, a comment button in the cursor/selection popup.
- Agent awareness: when you send, unresolved comments on the latest agent turn are attached as context ("User comments: on «…»: …").
- Check: comment on a diff line, teammate sees it in place, agent's next reply addresses it.

### Phase 4: Worktree sync between commits (the DeltaDB part, approximated)
- Per thread, an optional git worktree. A snapshot every N seconds when dirty, built with plumbing (`git stash create`-style commit-tree) and stored under `refs/hythe/threads/<id>/wip`. Never touches your branch or index.
- Participants fetch that ref and get a "latest work" diff, and can apply it (cherry-pick) into their tree. Live, per-keystroke sync for files already open reuses the relay's CRDT.
- Reuse the upstream strip: "Ana's thread has new work, apply?"
- Honest limit: this is checkpoint-level, not Delta's per-edit database.
- Check: owner edits, teammate sees the diff within one interval and applies it cleanly.

### Phase 5: Footer controls
- Model picker and effort picker, saved as `settings` events per thread. Pass the model through the CLI's flags (check `claude --help` for the current ones) and map effort to the agent's reasoning setting.
- Keep branch and +/- counts and add a sync indicator: pushed / pending / offline.
- Check: change the model mid-thread; next turn uses it and teammates see the setting.

### Phase 6: Review threads and landing
- A review thread is a new thread linked to a parent (`parent: thread-id` or a branch or snapshot). Reviewers comment and may ask the agent for fixes in their copy.
- Land = merge the accepted snapshot into your branch with a normal git merge and commit, so teammates outside Hythe still see ordinary history.
- Check: reviewer proposes a change in a review thread, owner lands it, `git log` shows it normally.

### Phase 7: Claude Code session import (cheap and high value)
- Claude Code writes each session to `~/.claude/projects/<project>/<session>.jsonl`. Watch that file and translate lines into thread events, so a session run in a plain terminal appears live as a thread you can share.
- Check: run `claude` in a terminal, watch messages and edits appear in Hythe.

### Phase 8: Read-only web view (optional)
- A thread exporter to static HTML on GitHub Pages. Skip WASM; it is large effort for little value here.

## 5. Order, size, risk

| Phase | Size | Notes |
|---|---|---|
| 1 Thread model + delete/archive | M | Unlocks everything; solves the "can't delete chats" complaint. |
| 3 Anchored comments | M | Mostly extends what exists. |
| 2 Live relay participants | M-L | Needs relay auth first. |
| 5 Pickers | S | |
| 7 Session import | S-M | Self-contained. |
| 4 Worktree sync | L | Hardest; accept checkpoint-level fidelity. |
| 6 Review threads | M | Depends on 1 and 4. |
| 8 Web view | S | Optional. |

Risks: the relay is unauthenticated and transcripts can contain secrets, so add tokens and a "share" confirmation that warns what's visible; chat and thread branches grow forever (prune or squash old threads); concurrent agent runs on one worktree need one owner per thread; the agent cost is on whoever runs it.

Suggested start: **Phase 1, then 3.** Together they replace the useless team chat with real, deletable, commentable threads, and everything after builds on them.
