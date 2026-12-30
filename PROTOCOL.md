# The local interface

`breadclipd` answers on `$XDG_RUNTIME_DIR/breadclip.sock`, for bread-shell and
any other panel. The socket is only for its owner. Send one JSON object on each
line, and read one line for each. A connection can be used again, and is closed
after 10 seconds without a request.

| Request | Answer, besides `"ok": true` |
|---|---|
| `{"type":"hello"}` | `protocol`, now 1, and `version` |
| `{"type":"list","limit":200,"primary":false}` | `entries`, pinned ones first, then the newest |
| `{"type":"pin","id":1,"pinned":true}` | |
| `{"type":"delete","id":1}` | |
| `{"type":"clear"}` | Pinned ones go too |

An entry has `id`, `time` (seconds since 1970), `mime`, `text` or `image` (the
path of a file), `pinned`, and `primary` (from the middle-click selection, which
`list` leaves out unless `primary` is true).

If something is wrong the answer is `{"ok":false,"error":"..."}`.

New requests and fields may be added at any time, so ignore what you do not
know. `protocol` only goes up when an old client could no longer work. Do not
read `history.db` yourself: its tables may change.
