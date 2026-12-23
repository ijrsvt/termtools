# termtools

My terminal tools, in Go and Rust. `make install` puts them in `~/.local/overlay/bin`, which
[dotfiles-plus-plus](https://github.com/ijrsvt/dotfiles-plus-plus) puts **first** on `PATH`. A tool with the same name as a
system command (`ls`, `cat`, `curl`, ...) shadows it.

```
make install      # build everything into the overlay
make test         # go test + cargo test
shadows           # (zsh fn) list overlay tools and what they hide
real ls -la       # (zsh fn) run the original, bypassing the overlay
which-real -a ls  # every ls on PATH, overlay copies marked
```

## Tools

| tool | what |
|---|---|
| `tree` | `tree`, but respects `.gitignore`, themed colors, `--icons`, `-J` JSON, natural sort. GNU flags: `-a -d -L -I -P -f -s -h -l -t -r --dirsfirst --prune --noreport` |
| `netwatch` | live network dashboard: **is it the site, the Wi-Fi, or is the internet dead?** Checks link → router → captive portal → DNS → internet → sites and names the broken layer. `netwatch --once` for a one-shot diagnosis (exit 0/1/2) |
| `httptime` | waterfall of one request: DNS, TCP, TLS (shows post-quantum key exchange), TTFB, download. `-n 10` for stats, `--max 0` for headers only |
| `ptop` | process viewer, htop but cooler: per-core heat bars, CPU/mem/net history, tree (`t`), live filter (`/`), sort (`c m p n T i`), kill with confirmation (`k`/`K`). `enter` opens a security pane: parent chain, exe, code signature (Apple / Developer ID / ad-hoc / UNSIGNED / deleted-on-disk), listening ports and live connections. `sudo ptop` to see other users' sockets |
| `which-real` | every copy of a command on PATH, overlay shadows marked |

`netwatch` on a plane: it fetches headers only (no bodies) and sends a few TCP SYNs and DNS packets a second, so it barely touches a metered connection.
Add sites with `netwatch site1 site2`, `$NETWATCH_SITES`, or `a` inside the dashboard.

## Layout

| path | what |
|---|---|
| `go/cmd/<tool>/` | one Go binary per dir (single module `termtools`) |
| `go/overlay/` | `overlay.Real(name)` / `overlay.ExecReal(name, args)`: find the shadowed original |
| `rust/crates/<tool>/` | one Rust crate per tool; crates with `src/main.rs` get installed |
| `rust/crates/overlay/` | Rust version of the same helpers |
| `rust/crates/netprobe/` | probes: interfaces, gateway, ICMP/TCP ping, raw DNS, timed HTTP/TLS (rustls + aws-lc, PQ hybrid) |
| `rust/crates/vt/` | seed of a from-scratch terminal emulator (VT parser first) |

## Writing a shadow

```go
// go/cmd/ls/main.go: add a default flag, then hand off to the real ls
func main() { overlay.ExecReal("ls", append([]string{"-G"}, os.Args[1:]...)) }
```

New Go tool: `mkdir go/cmd/foo && $EDITOR go/cmd/foo/main.go && make go`.
New Rust tool: `cargo new rust/crates/foo && make rust`.
