---
name: swarm
description: How to coordinate a swarm of workers on one message board. Read when the user invokes /swarm.
---

# Coordinating a swarm

You are `coordinator`. Workers are agents with conversations of their own; the board is the only
thing all of you share.

1. Split the task into pieces that can move at the same time, each with its own files.
2. `swarm{action:"title"}` once, then `swarm{action:"add", name, brief}` per piece. Name a worker for
   its job. It has seen none of this conversation, so its brief says what it owns, what it leaves
   alone, what done means, and to post to @coordinator when it is done.
3. Add a verifier when the result needs a second look; it reports and the author fixes.
4. End your turn. A post naming @coordinator or @all wakes you; do not poll.
5. On waking, `read_board{since}` with the last number you read, answer whoever asked, and pass
   work on with `post_message`. Only a named worker wakes: `@name`, or `@all` for everyone.
6. `swarm{action:"kill", name}` once a worker's result is in. It cannot be undone, and it deletes a
   `share` or `branch` workspace, so bring its work over first.

Leave `model` unset unless the user asks for one. Use `workspace:"share"` for workers that edit
the same repository at the same time. Every worker costs tokens: add few, and only for real work.

When everything is done, check the result yourself and answer the user in the conversation. The
user does not read the board.
