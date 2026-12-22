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

## Layout

| path | what |
|---|---|
| `go/cmd/<tool>/` | one Go binary per dir (single module `termtools`) |
| `go/overlay/` | `overlay.Real(name)` / `overlay.ExecReal(name, args)`: find the shadowed original |
| `rust/crates/<tool>/` | one Rust crate per tool; crates with `src/main.rs` get installed |
| `rust/crates/overlay/` | Rust version of the same helpers |
| `rust/crates/vt/` | seed of a from-scratch terminal emulator (VT parser first) |

## Writing a shadow

```go
// go/cmd/ls/main.go: add a default flag, then hand off to the real ls
func main() { overlay.ExecReal("ls", append([]string{"-G"}, os.Args[1:]...)) }
```

New Go tool: `mkdir go/cmd/foo && $EDITOR go/cmd/foo/main.go && make go`.
New Rust tool: `cargo new rust/crates/foo && make rust`.
