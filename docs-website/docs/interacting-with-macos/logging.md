---
title: Logging
sidebar_position: 8
---

# Logging

`mercury` appends records through `debug` to `~/Library/Logs/mercury/mercury.log` across runs. Each dispatch record contains the event, its effects and the resulting state.

`FREDDIE_LOG_MAX_BYTES` sets the size limit per log in bytes. A decimal integer from `1` through `18446744073709551615` is valid. An unset or invalid value uses the default of 10,000,000 bytes. For example, `FREDDIE_LOG_MAX_BYTES=20000000 mercury restart` sets a 20 MB limit. While the daemon runs, all clients use its limit. Without a running daemon, each command uses its own environment.

When the next record would exceed the limit, the writer retains the most recent complete records that fit alongside it, up to half the limit. The writer skips individual records larger than the limit. `mercury logs` continues following the file as older records expire.

```bash
mercury logs                 # records at info and above
mercury logs --level debug   # widen that
```

Every record carries the pid of the process that wrote it, because a client verb and the daemon both append to the one file. `pid=` is always the writer; a field naming some other process says which, as `stop`'s `daemon=` does.

## Nothing is printed

`mercury` sends output through `tracing`. The terminal and the log file each have a `tracing_subscriber` layer.

A client verb's level is its audience:

- `info!` is the verb's answer. It reaches stdout, and there is one per invocation.
- `warn!` and `error!` are problems the user has to see. They reach stderr.
- `debug!` is what the verb did along the way. Only the file keeps it.

The daemon is different: its terminal is its log in full, filtered by `--log-level`.

`LOG_LEVEL` sets what the terminal shows and nothing else, defaulting to `info`.
