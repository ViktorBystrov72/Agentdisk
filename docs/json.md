# JSON output

Pass `--json` to write the result to stdout. The examples below use made-up data.
Sizes are bytes. Times are whole seconds since 1970-01-01 UTC. An unavailable disk size is `null`, and a `newest_mtime` of zero means no modification time was recorded.
Read object fields by name and allow additional fields. Version 1 of each object format begins with `schema_version`.

## `scan`

```json
{"schema_version":1,"tool":"agentdisk","version":"0.3.1","generated":1700000000,"agents":[],"worktrees":[],"build_folders":[],"summary":{"agent_user_data_bytes":0,"agent_regenerable_bytes":0,"agent_other_bytes":0,"worktree_bytes":0,"worktree_reclaimable_bytes":0,"project_build_bytes":0,"project_build_reclaimable_bytes":0,"free_bytes":null,"total_bytes":null},"policies":{},"warnings":[]}
```

`tool` and `version` identify the binary. `generated` is the report time. Each row below contains a `totals` object with the measurement fields described under `size`.

- `agents` lists adapter IDs, agent names, descriptions (`what`), paths, data classes, whether the path is documented or nested, and an optional note.
- `worktrees` lists paths, repository and agent, Git HEAD and branch, locked/prunable/orphan status, the dirty-file count and the detected lockfile. Git details can be null.
- `build_folders` lists the path, folder name, ecosystem, project root, enclosing worktree if any, and rebuild instructions.
- `summary` reports allocated agent data by class, allocated and reclaimable worktree and project build bytes, and free and total disk space. Project build totals exclude folders already counted in worktrees.
- `policies` maps adapter IDs to policy descriptions. `warnings` lists problems encountered during the scan.

## `advise`

```json
[{"schema_version":1,"title":"Two projects share a lockfile","detail":"Both projects have a local dependency tree.","saving_bytes":4096,"commands":[]}]
```

The existing top-level array is preserved. Each suggestion carries its own version, title, explanation, estimated savings in bytes (or null), and suggested commands. No suggestions produce `[]`.

## `check`

```json
{"schema_version":1,"free_bytes":1073741824,"total_bytes":2147483648,"agent_worktrees":{"Example tool":2},"warnings":[]}
```

`free_bytes` and `total_bytes` describe the home volume. `agent_worktrees` maps each detected agent name to its worktree count. `warnings` contains messages about thresholds that were exceeded.

## `size`

```json
{"schema_version":1,"path":"sample/build","files":1,"dirs":1,"logical_bytes":200,"allocated_bytes":4096,"reclaimable_bytes":4096,"hardlinked_files":0,"links_skipped":0,"errors":0,"newest_mtime":1700000000}
```

`path` is the requested folder. `files` and `dirs` are counts. `logical_bytes` measures contents, `allocated_bytes` measures blocks on disk, and `reclaimable_bytes` estimates the blocks freed if the folder is removed. `hardlinked_files` counts files with multiple hard links, `links_skipped` counts skipped links, and `errors` counts unreadable entries. `newest_mtime` is the latest modification time.

With multiple paths, `size` and `explain` print an array in argument order. If processing a requested path fails (for example, it does not exist), its entry contains `schema_version`, `path` and `error`, and the command exits with code 1. A single such failure produces a diagnostic on stderr and exit code 2.

When an existing directory can be identified but some of its contents cannot be read, the traversal still returns a measurement. In that case `size` counts the traversal failures in `errors`, and `explain` returns its usual fields. Both commands can exit successfully with partial measurements.

## `explain`

```json
{"schema_version":1,"path":"sample/build","owner":null,"class":null,"verdict":"unknown","reason":null,"facts":[],"allocated_bytes":4096,"reclaimable_bytes":4096,"newest_mtime":1700000000}
```

`owner` and `class` may be null for unrecognized folders. `verdict` is `cleanable`, `keep` or `unknown`. `reason` explains a known verdict and `facts` lists observations. The measurement fields have the same units as `size`.

## `plan`

```json
{"schema_version":1,"id":"20990101-abcdef","created":1700000000,"total_bytes":0,"items":[],"skipped":[],"hints":[],"warnings":[]}
```

`id` identifies the saved plan and `created` is its creation time. `total_bytes` is the estimated reclaimable size of the planned items. Each item has a 1-based `number`, the same number accepted by `apply --only` and `apply --skip`. Each item also gives its `kind` (`worktree`, `build-folder` or `agent-cache`), `path`, optional `repo`, `agent`, `label`, `reason`, estimated `bytes` and `newest_mtime`. Each skipped item gives its path, label, reason and bytes. `hints` and `warnings` contain guidance and scan diagnostics. Running this command saves a plan.

## `plans`

```json
{"schema_version":1,"plans":[{"id":"20990101-abcdef","created":1700000000,"items":0,"total_bytes":0,"state":"empty","error":null}]}
```

`plans` lists saved plans newest first. Each entry gives the plan ID, creation time, item count, total reclaimable bytes, state and any error reading the plan. Journal states can appear together when only part of a plan was applied, restored or purged.

## `adapters`

```json
[{"schema_version":1,"id":"example","name":"Example tool","vendor":"Example project","verified":null,"paths":[{"id":"logs","template":"{home}/.example/logs","class":"regenerable","documented":true,"found":false}]}]
```

To preserve existing array readers, each adapter record carries its version. `id` identifies the adapter, `name` is its display name, `vendor` identifies its publisher, and `verified` is optional verification metadata. Each entry in `paths` gives the path ID, expansion template, data class, whether the path is documented and whether it was found locally.
