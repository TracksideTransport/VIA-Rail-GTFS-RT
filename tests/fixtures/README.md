# Test fixtures

Real VIA Rail data, committed verbatim (never edited, reformatted, or re-fetched piecemeal), so
tests run offline against the shapes the service meets in production.

| File | Source | Fetched | SHA-256 |
| --- | --- | --- | --- |
| `allData.json` | <https://tsimobile.viarail.ca/data/allData.json> | 2026-11-24 17:09 UTC | `e61e1b34d61c0bcc62bbca7bc915260de382e0318065c4d970044862eb77c604` |
| `viarail.zip` | <https://www.viarail.ca/sites/all/files/gtfs/viarail.zip> | 2026-11-24 17:10 UTC | `495cf169e6061ed4c1d823ec0c0824938efe2f04d8732291aac7bf41e5e426c5` |

Each was fetched once with `curl` and a generic `User-Agent` (`via-rail-gtfs-rt-fixture-fetch`).
`allData.json` is a snapshot of live train positions; `viarail.zip` is the static GTFS schedule
(its `feed_info.txt` covers 2026-11-02 to 2027-03-03).

## Attribution

`viarail.zip` contains VIA Rail Canada Inc. static GTFS data, used under the
[Open Government Licence - Canada, version 2.0](https://open.canada.ca/en/open-government-licence-canada):

> Contains information licensed under the Open Government Licence - Canada.
> Source: VIA Rail Canada Inc., static GTFS feed
> (https://www.viarail.ca/sites/all/files/gtfs/viarail.zip).

The tracker JSON (`allData.json`) is VIA Rail's public train-tracking data, kept here only as a
test input.
