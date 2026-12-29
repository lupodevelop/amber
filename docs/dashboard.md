# Dashboard

`amber-tui` shows the running machines in your terminal. It is installed with
`amber` and needs the daemon:

```sh
amber up
amber-tui
```

| Tab | Shows |
| --- | --- |
| fleet | Machines, their memory and forwarded ports |
| console | The selected machine's output, live; you can type into it |
| metrics | Memory use of each machine over the last 20 minutes |
| templates | Images named in `amber.toml`, and built templates with the copies ready for `fork` |

| Key | Action |
| --- | --- |
| `Tab` | Next tab |
| `j`, `k` or arrows | Select a machine |
| `n` | Start a machine |
| `p` | Pause or resume |
| `b` | Ask the guest to give back half its memory |
| `x` | Kill, after a confirmation |
| `i` | Type into the console |
| `PgUp`, `PgDn`, `f` | Scroll the console, or follow it again |
| `?` | Show all keys |
| `q` | Quit; the machines keep running |

Several people can watch and type into the same console.
`amber logs -f <id>` shows the same output without the dashboard.

The console assumes a guest terminal of 80 by 24. Set `AMBER_TUI_SIZE=COLSxROWS`
if yours differs.
