# Introduction

A read-only FUSE filesystem that presents a re-tagged, reorganized view of
your music library — without modifying or duplicating a single byte of the
original audio. Fix tags, art, and folder structure in a SQLite store; the
mount shows a clean library while your files stay exactly as they are.

## What it's for

- **A clean view of a messy library.** Your files keep their on-disk chaos;
  the mount presents one consistent, template-driven tree for players and
  media managers.
- **Tag editing without touching files.** Edit the SQLite store (directly,
  or via the [beets plugin](integrations/beets.md),
  [Picard plugin](integrations/picard.md), or
  [Lidarr integration](integrations/lidarr.md)) and the mounted view
  updates live — no remount, no rewrite, no re-rip anxiety.
- **Lossless-by-construction experimentation.** Change your tags, try a different
  organization scheme, new cover art — the originals are
  only ever read. Backing up your edits is as easy as [copying one file](guide/maintenance.md#copying-the-store-first).
- **Hash-stable by construction.** The mount never rewrites a byte, so each
  backing file's checksum is exactly what it was the day it arrived — anything
  verified by hash keeps verifying, and anything you're seeding keeps seeding,
  however aggressively you retag and reorganize the view on top.

> **Note:** This project was built with AI. The general workflow was to use the [superpowers](https://github.com/obra/superpowers) skills to provide a framework. Claude Opus was used to write plans and specs which were then implemented by another model, primarily MiMo v2.5.
>
> One of my goals in building this project was to "vibe code" something that was decisively not slop. I believe I've realized that objective and I hope that you take the project on its merits.
>
> If you disagree, please let me know! I'd love to know where I came up short so I can improve things.

## What it supports

- **Formats:** FLAC, MP3, M4A/M4B, Ogg (Opus, Vorbis and FLAC) and WAV, with cover art. [Formats](formats/overview.md)
  has what each can hold.
- **Systems:** Linux and FreeBSD. It compiles on macOS, where a mount has not been tested yet
  ([Platform support](guide/installation.md#platform-support)).
- **Tag editors:** [beets, Picard and Lidarr](integrations/overview.md), or anything that can write to SQLite.

## Where to start

- **New here?** The [quick start](guide/quick-start.md) has your library mounted in a few commands.
- **Coming from 1.x?** 2.0.0 needs a one-time upgrade of the store. Follow the
  [release notes](release-notes.md#upgrading-from-v130).
- **Something is wrong?** [Troubleshooting](guide/troubleshooting.md).
- **Want to know how it works?** The [architecture overview](architecture/overview.md).
- **Want to help?** [Getting set up](contributing/setup.md).
