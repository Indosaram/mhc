# Lock acquisition — clean-room spec

Behaviour reference: `crates/omo/memory-core/src/locks/acquire.rs`. Implemented from scratch in
`crates/maho-memory/src/lock_acquire.rs`.

A lock file is the only thing stopping two processes from rewriting the same memory file. Its two
failure modes are asymmetric and both silent:

- **Two owners at once** — a memory write is replaced by a concurrent one, with no error anywhere.
- **A dead owner that never yields** — every later writer waits forever on a lock nobody holds.

Everything below follows from refusing both.

## Publication is atomic and never overwrites

```
write record JSON to <lock>.candidate-<nonce>   (create_new, fsync)
hard_link(candidate, <lock>)
  Ok              -> acquired
  AlreadyExists   -> someone else holds it
remove_file(candidate)                          (always; a failure does not undo a published lock)
```

FAT and exFAT have no hard links. When the link fails for that reason (unsupported, `EPERM`, `ENOTSUP`,
`ERROR_INVALID_FUNCTION`, `ERROR_NOT_SUPPORTED`), the record is written to `<lock>` itself with
`create_new`: still only one process can create it. A write that fails removes the file and is
reported; one that was interrupted leaves an unreadable record, which the grace window below covers.

`hard_link` is the primitive because it fails atomically when the target exists. A
`create`+`write` sequence would expose an empty lock file to readers and would overwrite on a
`truncate(true)` bug. The candidate is always unlinked — including when the link lost — so a failed
acquire leaves no `*.candidate-*` debris for the sweep to reason about.

## Release only removes your own lock

`release(path, nonce)` re-reads the record and removes the file **only** if `record.nonce == nonce`.

Without that check, this sequence destroys mutual exclusion: A's lease is reclaimed as stale, B
acquires, A finishes and deletes the file — then C acquires while B still believes it is exclusive.

Reading the record and unlinking the path are two steps, so every removal (release and reclamation)
holds the operating system's lock on `<lock>.removal` across both. Publishing never overwrites, so
while a remover holds that lock the file it read is the file it unlinks. The `.removal` file is empty
and stays in place; the OS lock ends with the process that held it.

## The holder lock

An acquirer first takes the operating system's lock on `<lock>.holder`, without waiting, and keeps it
until its lock file is removed again. If somebody else has it, the lock is held. A record written
under it carries `holder_lock: true`. The system frees the lock when the process ends in any way, so
whoever gets it while such a record is present knows that the record's owner is gone, whatever its
host name or pid says. This is what recovers a lock left in a container or under an old host name.

- The lock file itself is never locked: Windows does not let others read a locked file.
- `.holder` stays in place and is never removed.
- Where the file cannot be opened or the file system has no locks, the record does not carry the flag
  and the table below decides by host and pid. A flagged record is then kept.
- Limit: a network or shared file system that accepts locks but does not pass them on to the other
  machine makes a live owner there look gone.

## Reclamation needs proof, not age

| situation | verdict |
|-----------|---------|
| owner with `holder_lock`, its `.holder` lock is free | `ProvenDead` |
| owner with `holder_lock`, somebody has the `.holder` lock | `Alive` |
| owner with `holder_lock`, the `.holder` lock cannot be queried | `Unknown` |
| any other owner record, on another host | `Unknown` — this process cannot observe that host's process table |
| the same, host `unknown` while this host has a name | `Unknown` — the contention message says when to delete the file |
| owner on this host, liveness probe says alive | `Alive` |
| owner on this host, liveness probe says dead | `ProvenDead` |
| parseable owner, no probe available | `Unknown` |
| unreadable record, older than the grace window | `ProvenDead` |
| unreadable record, inside the grace window | `Unknown` |

Only `ProvenDead` permits removing the file. `Unknown` is deliberately **not** `Dead`: reclaiming a
lock whose owner may still be running hands the resource to a second writer.

An unreadable record is normally a publisher mid-write — the file exists, the body has not landed. The
5 s `INCOMPLETE_LOCK_GRACE_MS` window is what separates "being written" from "abandoned"; treating
fresh partial locks as stale would delete locks that are about to be held.

## Acquisition is a bounded two-attempt loop

Attempt the link; if it lost, classify the owner. If `ProvenDead`, take the
removal lock, classify again, and only if it is still `ProvenDead` unlink and retry **once**. A second
loss is reported as contention, not retried forever: a live writer that keeps winning is a fact the
caller must see, and an unbounded loop would hang the agent turn.

## Scoped execution

`try_acquire` returns a guard that releases on drop, so `with_lock` releases on both success and body
failure. A release failure is swallowed **by design** — the body's own error is what the caller acts
on, and a lock left behind is reclaimed by the same `ProvenDead` path: its `.holder` lock is free.

## What is injected

`Liveness` and `LocalHost` are traits, and `now` is a parameter. Dead-owner reclamation is therefore
tested deterministically without spawning, killing or waiting on real processes.
