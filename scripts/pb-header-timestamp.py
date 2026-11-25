#!/usr/bin/env python3
"""Print the FeedHeader.timestamp (POSIX seconds) of a GTFS-Realtime FeedMessage file.

    pb-header-timestamp.py <feed.pb>

validate-feeds.yml sets each golden feed's modification time to this value, because the
GTFS-Realtime validator treats a file's modification time as the "current time" it validates
against, and the golden feeds describe a fixed past moment. Standard library only; run it with
`python3 -I`. A FeedMessage starts with field 1 (header, length-delimited); inside it,
field 3 is the timestamp varint.
"""
import sys


def varint(buf, i):
    value = shift = 0
    while True:
        b = buf[i]
        i += 1
        value |= (b & 0x7F) << shift
        if not b & 0x80:
            return value, i
        shift += 7


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    with open(sys.argv[1], "rb") as f:
        buf = f.read()
    if not buf or buf[0] != 0x0A:
        sys.exit("pb-header-timestamp: not a FeedMessage (no header field first)")
    length, i = varint(buf, 1)
    end = i + length
    while i < end:
        tag, i = varint(buf, i)
        field, wire = tag >> 3, tag & 7
        if wire == 0:
            value, i = varint(buf, i)
            if field == 3:
                print(value)
                return
        elif wire == 2:
            n, i = varint(buf, i)
            i += n
        else:
            sys.exit(f"pb-header-timestamp: unexpected wire type {wire} in the header")
    sys.exit("pb-header-timestamp: the header has no timestamp")


main()
