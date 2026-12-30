# Configuration file

`amber.toml` names templates and sets limits for the whole fleet. It is
optional. amber reads it from the current directory; for the daemon, that is the
directory where you ran `amber up`.

```toml
[fleet]
ram_budget = "4GiB"
pool_size  = 2

[template.pytools]
image   = "python:3.12-slim"
ram_cap = "384MiB"
vcpus   = 2

[template.pytools.env]
PYTHONUNBUFFERED = "1"
```

Use the name where a command takes an image:

```sh
amber run pytools -- python -c 'print(1)'
amber template pytools ./py
```

A file that does not parse is ignored with a warning.

## `[fleet]`

| Key | Effect |
| --- | --- |
| `ram_budget` | Most memory that all machines together may reserve; unlimited if unset |
| `pool_size` | Copies of a template kept ready for `amber exec` and `amber fork` (default 1) |

Each machine reserves its full memory limit, not what it uses. A machine that
does not fit is refused. Copies waiting in the pool are stopped first to make
room for others.

## `[template.<name>]`

| Key | Effect |
| --- | --- |
| `image` | Image to boot; required |
| `ram_cap` | Guest memory (default `512MiB`) |
| `vcpus` | Guest CPUs, from 1 to 8 (default 1) |
| `env` | Variables added to the image's, or replacing them |
| `disks` | Data disks, `["path", "path:ro"]` |
| `disk_bps`, `net_bps` | Limits in bytes per second, with a one-second burst |

Sizes accept `KiB`, `MiB` and `GiB`, or `KB`, `MB` and `GB`. The options of
`amber run` and the [environment variables](reference.md#environment-variables)
take precedence over the file.
