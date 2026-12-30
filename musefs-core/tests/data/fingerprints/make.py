"""Writes the files that `tests/fingerprints.rs` scans, and `expected.json`, their fingerprints.

It shares no code with musefs: it builds each file out of its parts, so it knows where they
are, and hashes them as `docs/src/architecture/store.md` describes. Run it to add a file.
A value for a file that was there before may change only with a sign-off, and once 2.0.0 is
released only along with a migration that clears the fingerprints in the store.
"""

import base64
import hashlib
import json
from pathlib import Path
from struct import pack

HERE = Path(__file__).parent
SAMPLE = 8 * 1024
PNG = b"\x89PNG\r\n\x1a\n not really"


def lengths_first(*fields):
    return b"".join(pack("<Q", len(field)) + field for field in fields)


def fingerprint(fmt, offset, audio, parts):
    if len(audio) <= 3 * SAMPLE:
        samples = audio
    else:
        middle = (len(audio) - SAMPLE) // 2
        samples = audio[:SAMPLE] + audio[middle : middle + SAMPLE] + audio[-SAMPLE:]
    fields = lengths_first(
        b"musefs-fingerprint-v3",
        fmt.encode(),
        pack("<Q", offset),
        pack("<Q", len(audio)),
        hashlib.sha256(lengths_first(*parts)).digest(),
        samples,
    )
    return hashlib.sha256(fields).hexdigest()


def noise(length):
    """Bytes that are nowhere the same, and never those that a frame or a tag starts with."""
    blocks = (hashlib.sha256(pack("<Q", i)).digest() for i in range(length // 32 + 1))
    return bytes(byte & 0x7F for byte in b"".join(blocks)[:length])


def crc(data, bits, poly):
    value = 0
    for byte in data:
        value ^= byte << (bits - 8)
        for _ in range(8):
            value = (value << 1) ^ (poly if value >> (bits - 1) else 0)
            value &= (1 << bits) - 1
    return value


# Tags


def syncsafe(n):
    return bytes((n >> shift) & 0x7F for shift in (21, 14, 7, 0))


def id3v2(*frames, footer=False):
    body = b"".join(name + syncsafe(len(data)) + b"\0\0" + data for name, data in frames)
    rest = b"\x04\0" + (b"\x10" if footer else b"\0") + syncsafe(len(body))
    return b"ID3" + rest + body + (b"3DI" + rest if footer else b"")


TITLE = (b"TIT2", b"\x03A title")
CREDITS = (b"TIPL", b"\x03producer\0Ann\0arranger\0Bo\0")
COVER = (b"APIC", b"\0image/png\0\x03front\0" + PNG)
ID3V1 = b"TAG" + b"An old title".ljust(125, b"\0")


def ape():
    item = pack("<II", 3, 0) + b"Title\0Ape"
    ends = (0xA0000000, 0x80000000)
    first, last = (
        b"APETAGEX" + pack("<IIII", 2000, len(item) + 32, 1, flags) + bytes(8) for flags in ends
    )
    return first + item + last


def comments(*fields):
    body = pack("<I", 4) + b"test" + pack("<I", len(fields))
    return body + b"".join(pack("<I", len(field)) + field for field in fields)


PICTURE = (
    pack(">II", 3, 9) + b"image/png" + pack(">I", 5) + b"front" + bytes(16) + pack(">I", len(PNG))
) + PNG
PICTURE_COMMENT = b"METADATA_BLOCK_PICTURE=" + base64.b64encode(PICTURE)
STREAMINFO = bytes.fromhex("10001000 000000 000000 0ac442f0 00000000") + bytes(16)


def flac_block(kind, body, last=False):
    return bytes([kind | (0x80 if last else 0)]) + pack(">I", len(body))[1:] + body


# Files. Each is: format, extension, what is before the audio, the audio, what is after it,
# and the parts outside the audio that are hashed.


def flac(length):
    header = b"\xff\xf8\xc9\x18\0"
    frame = header + bytes([crc(header, 8, 0x07)]) + noise(length)
    audio = frame + pack(">H", crc(frame, 16, 0x8005))
    blocks = [flac_block(0, STREAMINFO), flac_block(4, comments(b"TITLE=A title"))]
    front = id3v2(TITLE) + b"fLaC" + b"".join(blocks) + flac_block(6, PICTURE, last=True)
    return "flac", "flac", front, audio, ID3V1, [front]


def mp3(length):
    # Frames of 128 kbit/s at 44.1 kHz.
    payload = noise(length)
    frames = [payload[at : at + 413].ljust(413, b"\0") for at in range(0, length, 413)]
    audio = b"".join(b"\xff\xfb\x90\0" + frame for frame in frames)
    front = id3v2(TITLE, CREDITS, COVER) + ape() + bytes(20)
    first = id3v2((b"TALB", b"\x03An album"), footer=True)
    # A tag of this version replaces those before it, so the last one has it all.
    second = id3v2(TITLE, CREDITS, COVER, footer=True)
    return "mp3", "mp3", front, audio, first + second + ID3V1, [front, first, second]


def wav(length):
    def chunk(name, body):
        return name + pack("<I", len(body)) + body

    def padded(chunk):
        return chunk + bytes(len(chunk) % 2)

    audio = noise(length)
    info = chunk(b"LIST", b"INFO" + padded(chunk(b"IART", b"An artist\0")))
    code_page = chunk(b"CSET", pack("<HHHH", 1252, 0, 0, 0))
    tag = id3v2(TITLE, CREDITS, COVER)
    tag = chunk(b"id3 ", tag + bytes(1 - len(tag) % 2))
    assert len(tag) % 2 == 1
    upper = chunk(b"ID3 ", id3v2((b"TALB", b"\x03An album")))
    unread = [chunk(b"bext", b"unread"), chunk(b"LIST", b"adtl")]
    after = [info, unread[0], code_page, tag, unread[1], upper]
    after = bytes(length % 2) + b"".join(padded(chunk) for chunk in after)
    head = chunk(b"fmt ", pack("<HHIIHH", 1, 1, 44100, 44100, 1, 8))
    head = b"WAVE" + head + chunk(b"fact", pack("<I", length)) + b"data" + pack("<I", length)
    size = pack("<I", len(head) + length + len(after))
    front = id3v2((b"TPE2", b"\x03A band")) + b"RIFF" + size + head
    return "wav", "wav", front, audio, after, [front, info, code_page, tag, upper]


def m4a(length):
    def box(kind, *bodies):
        body = b"".join(bodies)
        return pack(">I", 8 + len(body)) + kind + body

    def item(name, kind, value):
        return box(name, box(b"data", pack(">II", kind, 0), value))

    def handler(kind):
        return box(b"hdlr", bytes(8), kind, bytes(13))

    ftyp, unread = box(b"ftyp", b"M4A isom"), box(b"free", b"unread")
    tags = box(b"ilst", item(b"\xa9nam", 1, b"A title"), item(b"covr", 14, PNG))
    tags = box(b"udta", box(b"meta", bytes(4), handler(b"mdirappl"), tags))

    def movie(offset):
        table = box(b"minf", box(b"stbl", box(b"stco", pack(">III", 0, 1, offset))))
        track = box(b"trak", box(b"mdia", handler(b"soun"), table))
        return box(b"moov", box(b"mvhd", bytes(8)), track, tags)

    moov = movie(len(ftyp + unread + movie(0)) + 8)
    front = ftyp + unread + moov + pack(">I", 8 + length) + b"mdat"
    return "m4a", "m4a", front, noise(length), ID3V1, [ftyp, moov]


def ogg(fmt, extension, headers, length):
    def page(number, packet, first=False):
        lacing = b"\xff" * (len(packet) // 255) + bytes([len(packet) % 255])
        start = b"OggS\0" + (b"\x02" if first else b"\0") + bytes(8) + pack("<II", 7, number)
        end = bytes([len(lacing)]) + lacing + packet
        return start + pack("<I", crc(start + bytes(4) + end, 32, 0x04C11DB7)) + end

    pages = [page(i, packet, first=i == 0) for i, packet in enumerate(headers)]
    front = id3v2(TITLE) + b"".join(pages)
    return fmt, extension, front, page(len(headers), noise(length)), ID3V1, [front]


def opus(length):
    tags = comments(b"TITLE=A title", PICTURE_COMMENT)
    head = b"OpusHead\x01\x02\x38\x01\x80\xbb\0\0\0\0\0"
    return ogg("opus", "opus", [head, b"OpusTags" + tags], length)


def vorbis(length):
    head = b"\x01vorbis" + pack("<IBIIII", 0, 2, 44100, 0, 192000, 0)[:21] + b"\xb8\x01"
    tags = b"\x03vorbis" + comments(b"TITLE=A title", PICTURE_COMMENT) + b"\x01"
    return ogg("vorbis", "ogg", [head, tags, b"\x05vorbis"], length)


def oggflac(length):
    head = b"\x7fFLAC\x01\0\0\x02fLaC" + flac_block(0, STREAMINFO)
    tags = flac_block(4, comments(b"TITLE=A title"))
    return ogg("oggflac", "oga", [head, tags, flac_block(6, PICTURE, last=True)], length)


def main():
    expected = {}
    for make in (flac, mp3, wav, m4a, opus, vorbis, oggflac):
        # The audio of the first is hashed whole, of the second three samples.
        for size, length in (("short", 2001), ("long", 30001)):
            fmt, extension, front, audio, after, parts = make(length)
            assert (len(audio) > 3 * SAMPLE) == (size == "long")
            name = f"{fmt}-{size}.{extension}"
            (HERE / name).write_bytes(front + audio + after)
            expected[name] = fingerprint(fmt, len(front), audio, parts)
    (HERE / "expected.json").write_text(json.dumps(expected, indent=2) + "\n")


if __name__ == "__main__":
    main()
