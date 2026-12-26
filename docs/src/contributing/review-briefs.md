# Review briefs

Before a major release, someone other than the author reviews the branch, once for each
area below. Seven such reviews of 2.0.0 found 36 faults that the author and the tests had
missed ([#874](https://github.com/Sohex/musefs/issues/874)).

One reviewer takes one brief, and knows neither the other reviews nor what the author
thinks is weak. The branch does not change while reviews run. Every finding becomes an
issue once it has been reproduced, and every one that is fixed adds to a harness, or to a
[guarantee](guarantees.md).

## For every review

> Review the branch at this commit against `main`, together with what it keeps from before.
> Work in a copy, and leave the checkout as it is. Read the guarantees page. Try to break
> what it promises for your area, and look for what it should promise and does not.
>
> Reproduce what you report, with the real binary, on a real mount or with the real
> plugin. Give the steps, what you saw, and what should have come out. Keep apart what you
> have seen and what you only take to be so. Sort by what it does to a user: lost data
> first, then wrong audio, then what stalls or misleads. Say what you tried that held.

## The whole branch

> What would you not want to ship? Follow a user from 1.x through the release notes and the
> upgrade to daily use. Check the docs and the flags' help against what the program does.

## Freshness and caching

> Can a read, a size, a time or a name come from an older state, or from another track?
> Hold files and folders open across refreshes. Rewrite files so that size and times stay
> the same. Try both settings of `--keep-cache`, one worker, and case folding.

## Deletion

> List every place that deletes a track, a tag, a picture or a file, with what it relies
> on. For each: can that be wrong, out of date, or about something the user did not name?
> Drives that are not there, links, moves, copies, and a second program that writes between
> the check and the act.

## Migration

> Is there a store or a snapshot that opens, whatever happens? Kill it, fill the disk,
> damage the store, choose names that collide, run two at once. Then go back to the version
> before.

## Audio

> Does a player that knows nothing of musefs play the served file as it plays the original?
> Take files from many encoders. Make their containers inconsistent, and put into the audio
> what looks like metadata. Compare decoded samples, not bytes.

## Concurrency and memory

> What waits for what? Slow down one disk, and measure everything else, with one worker and
> with many. Let the mount run through many refreshes with files and folders open, and
> account for what stays in memory. Unmount in the middle of it.

## Plugins

> beets, Lidarr and Picard on one store, in the order people use them. What does each
> change that another wrote? Let syncs overlap, fail half-way, and run out of order. Use a
> real Lidarr, and some thousands of files.
