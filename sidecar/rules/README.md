# devtunnel-rules

Decisions proved with [Verus](https://github.com/verus-lang/verus) for every input. An
ordinary build erases the proofs. Check them with `scripts/verus.sh`.

| Module | What is proved |
|--------|----------------|
| `retry::delay` | The reconnect wait is exactly `base`, `2 * base`, ... up to `max`: it never overflows, never shrinks after another failure, and never drops below `base` |
| `retry::expires_within` | Exact on unbounded integers; a token without an expiry never counts as expiring |
| `tunnel_ref::parse` | Accepts exactly the valid references and returns the parts they were written from; two different references are never written the same; neither part can hold a character that means something in a URL |

Assumed, not proved: Verus itself, and that the sidecar passes these functions the right values.
The reconnect loop, HTTP, sign-in, files and the relay are tested, not proved.
