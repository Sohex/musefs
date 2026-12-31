# Path templates

A template says which folder and name each song gets in the mount. It is made of tag names and plain text:

```bash
musefs mount ~/mnt/music --db library.db --template '$albumartist/$album/$title'
```

That is the default, and gives `ABBA/Arrival/Dancing Queen.flac`. Put the template in single quotes, so
that the shell leaves the `$` alone. musefs adds the extension, so leave it out.

**Try a template before you mount.** `--dry-run` checks it, prints a sample of the paths and how many files
and folders there would be, and exits:

```bash
musefs mount --db library.db --dry-run \
    --template '$albumartist/[${date:year} - ]$album/${tracknumber:02} $title'
```

## Syntax

| Write | To get | Example |
| ----- | ------ | ------- |
| `$field`, `${field}` | The value of a tag | `$artist`, `$album`, `$title`, `$genre` |
| `${a\|b}` | The first of these that the song has | `${albumartist\|artist}` |
| `[ … ]` | The text in it, only if a field in it is there | `$album[ - CD $discnumber]` gives `Album - CD 2`, or `Album` |
| `${field:02}` | A number padded with zeros | `${tracknumber:02}` gives `03` |
| `${field:year}` | The year of a date | `${date:year}` gives `1999` for `1999-04-05` |
| `${field:.1}` | The first characters | `${albumartist:.1}` gives `A` for ABBA |
| `${field:-.4}` | The last characters | `${catalognumber:-.4}` gives `3420` for `CAD 3420` |
| `$!{field}` | A whole path from one tag | `$!{beets_path}` |
| `$[`, `$]` | A literal bracket | |

Any tag in the store works as a field, in upper or lower case. Everything else is plain text.

## Examples

| Template | A path |
| -------- | ------ |
| `$albumartist/$album/${tracknumber:02} $title` | `ABBA/Arrival/02 Dancing Queen.flac` |
| `$albumartist/[${date:year} - ]$album/$title` | `ABBA/1976 - Arrival/Dancing Queen.flac` |
| `${albumartist:.1}/$albumartist/$album/$title` | `A/ABBA/Arrival/Dancing Queen.flac` |
| `$albumartist/$album[/CD $discnumber]/$title` | `ABBA/Arrival/CD 1/Dancing Queen.flac` |

## When a tag is missing

musefs takes the first of these that there is:

1. The value of the field.
2. What `--fallback FIELD=VALUE` gives for that field. Repeat the flag for more fields.
3. In a chain such as `${albumartist|artist}`, the same two for the next field, and so on.
4. `--default-fallback`, which is `Unknown` unless you change it.

```bash
musefs mount ~/mnt/music --db library.db \
    --default-fallback Unknown \
    --fallback albumartist='Unknown Artist'
```

A field in a `[ … ]` section is optional: if none in the section is there, the section is left out.

**To hide such songs instead, use `--skip-on-missing`.** It drops a track from the mount if a field outside
of `[ … ]` is found nowhere but in `--default-fallback`. A field that its own `--fallback` fills counts as
found. This suits a tool that tags only some tracks: `--template '$!{beets_path}' --skip-on-missing` hides
those that beets left without a `beets_path`, such as deduplicated albums. A file that is open when its
track drops out can be read to its end.

## Names musefs makes

- **The extension** is `.flac`, `.mp3` or `.wav` as in the original, and `.m4b` for an audiobook that is
  called so, or else `.m4a`. For an Ogg file it goes by the codec, whatever the original is called: `.opus`,
  `.ogg` for Vorbis and `.oga` for FLAC.
- **Two songs with the same path** get a ` (2)`, ` (3)` and so on, always in the same way.
- **A `/` in a tag** becomes `_`, except in `$!{field}`.
- **Long names** are cut to 255 bytes, never within a character, and keep the extension.
- **A field that is exactly `.` or `..`** is dropped, since no folder can have that name.

## Details

### What goes for every `:` form

`:02`, `:year`, `:.1` and `:-.4` all follow these rules:

- They work only in braces: `$tracknumber:02` is `$tracknumber` and then the text `:02`.
- There can be one, after the last field of a chain. It applies to whichever field is used:
  `${originaldate|date:year}`. One on an earlier field is an error.
- They apply to a `--fallback` value too, but not to `--default-fallback`.
- They do not work on `$!{field}`.
- A tag whose name has a colon in it takes one more colon at its end: `${my:key:}`, and in a chain
  `${my:key:|title}`. That goes for the M4A tags that musefs has no name for (`${mp4:©nrt:}`), and for the
  comments and lyrics of MP3s. Some of those end in a colon already: a comment with a language and no
  description is `id3:COMM:eng:`, so write `${id3:COMM:eng::}`.

### Zero-padding

`${field:0<width>}` puts zeros in front of the number that a value begins with, up to a width of 255. It
never cuts: `123` stays `123` with `:02`. A value that does not begin with a digit stays as it is, such as
`A1`. Of a track number like `3/12`, common in M4A, only the first number is padded: `03_12`.

The width is the same for the whole mount. An album with more than 99 tracks has `99` and then `100` under
`:02`, which a plain sort puts between `10` and `11`. Use `:03` if you have such albums.

### Years

`${field:year}` takes four digits at the start of the value, or else at its end. They must not be part of
a longer number, nor `0000`. So `1999`, `1999-04-05` and `05.04.1999` all give `1999`. Nothing else is
checked: `Live at 1200` has the year `1200`.

A value without a year, such as `19990405` or `05.04.99`, counts as missing, and the search goes on
[in the usual order](#when-a-tag-is-missing). With `${originaldate|date:year}`, a
`--fallback originaldate=1990` is therefore used before the `date`. **With `--skip-on-missing`, a track is
hidden if no field of the chain has a year that can be read**, in its value or its `--fallback`, unless the
field is in a `[ … ]` section.

### Cutting

`${field:.<n>}` keeps the first `n` characters, and `${field:-.<n>}` the last, from 1 to 255. A shorter
value stays whole.

The length is fixed. So taking the label and the number out of a catalog number, as `${catalognumber:.3}`
and `${catalognumber:-.4}` do for `CAD 3420`, suits labels whose numbers all look alike.

A cut takes the characters as they are. `a` and `A` get a folder each, unless the mount
[ignores case](mounting.md#upper-and-lower-case). A space at the end stays, and an accent that is stored as
a character of its own can be cut off. **An artist such as `.38 Special` gets no folder for its letter**,
since a folder cannot be called `.`: it is listed beside the letters.

### Whole paths from a tag

`$!{field}` keeps each `/` of the value as a folder, so that another tool can work out the path. Each part
is cleaned up like any other name, and empty ones, `.` and `..` are dropped. beets uses it for
[`beets_path`](../integrations/beets.md).

### Errors

A template with a mistake is refused before anything is mounted, with a message that names it: a `[` or `${`
that is not closed, a `:` form that does not exist (`${title:2x}`), or one where it cannot be.
