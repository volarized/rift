error_namespace! {
    cli;

    command_schema_invalid {
        message = "the generated schema for command `rift {command}` is malformed: {detail}",
        action = "fix the command outcome schema and regenerate the CLI reference",
        fields = {
            command: required(string),
            detail: required(string),
        },
    }

    config_hold_failed {
        message = "the running rift server could not be asked to keep its settings, so the configuration was not written: {path}",
        action = "make the file writable by its owner, or run the command without `--no-restart` to restart the server with the new value",
        fields = {
            path: required(path),
            source: required(source),
        },
    }

    config_home_unresolved {
        message = "the operator's home directory could not be resolved",
        action = "set HOME (or USERPROFILE on Windows), then retry the config command",
        fields = {
            checked: required(string),
        },
    }

    config_restart_failed {
        message = "the configuration was written, but the rift server did not restart",
        action = "fix the value, for example `rift config set server.port 39123`, then start the server with `rift server start`",
        fields = {
            source: required(cause, hidden),
        },
    }

    config_write_failed {
        message = "configuration could not be written: {path}",
        action = "check the file and directory permissions, then retry the config command",
        fields = {
            path: required(path),
            source: required(source),
        },
    }

    configure_link_outside {
        message = "`{link}` resolves to `{target}`, outside the folder `rift configure` writes in",
        action = "replace the link with a regular file or folder, or name the target with `--path`",
        fields = {
            link: required(path),
            target: required(path),
        },
    }

    configure_mcp_agent_folder_missing {
        message = "`rift configure mcp --agent omnigent` writes into an Omnigent agent folder, and this folder has no `{config}`",
        action = "run the command from the Omnigent agent folder, the one with `config.yaml`, or name its server file with `--path <agent>/tools/mcp/rift.yaml`",
        fields = {
            config: required(path),
        },
    }

    configure_mcp_path_unsupported {
        message = "`rift configure mcp --path` takes a `.json`, `opencode.jsonc`, `.toml`, or `.yaml` file: {path}",
        action = "name a `.json` file for the `mcpServers` shape, `opencode.json` or `opencode.jsonc` for the OpenCode `mcp.servers` shape, a `.toml` file for the Codex `mcp_servers` shape, or a `.yaml` file for an Omnigent server file",
        fields = {
            path: required(path),
        },
    }

    configure_mcp_unparsable {
        message = "the MCP configuration could not be read as a document `rift configure mcp` can merge into: {path}",
        action = "fix or remove the file, then run `rift configure mcp` again",
        fields = {
            path: required(path),
            source: required(source, hidden),
        },
    }

    configure_skill_remove_failed {
        message = "the Rift skill could not be removed: {path}",
        action = "ensure the target directory is writable, then run the same command again",
        fields = {
            path: required(path),
            source: required(source),
        },
    }

    configure_skill_template_missing_tool {
        message = "the generated Rift skill names a tool the served MCP surface does not have: {tool}",
        action = "rebuild rift so the binary and its served tool surface match, then run the same command again",
        fields = {
            tool: required(string),
        },
    }

    configure_write_failed {
        message = "a file `rift configure` writes could not be written: {path}",
        action = "ensure the target directory is writable, then run the same command again",
        fields = {
            path: required(path),
            source: required(source),
        },
    }

    index_compact_failed {
        message = "the index compaction the serving rift server ran failed: {detail}",
        action = "fix the reported cause and run the compaction again; `rift server logs --level error` shows what the server recorded",
        fields = {
            detail: required(string),
            server_slug: optional(string),
        },
    }

    index_operation_incomplete {
        message = "the index {operation} failed for {failed} of {total} indexes: {detail}",
        action = "fix the cause reported for each failed index and run the command again",
        fields = {
            detail: required(string),
            failed: required(unsigned),
            operation: required(string),
            server_slug: optional(string),
            total: required(unsigned),
        },
    }

    index_sync_failed {
        message = "the index sync the serving rift server ran failed: {detail}",
        action = "fix the reported cause and run the sync again; `rift server logs --level error` shows what the server recorded",
        fields = {
            detail: required(string),
            server_slug: optional(string),
        },
    }

    index_sync_served {
        message = "a rift server serves this workspace and did not take the sync",
        action = "wait until `rift server status` reports serving and retry, or run `rift server stop` and sync again",
        fields = {
            detail: optional(string),
            listening: optional(string),
            pid: optional(pid),
        },
    }

    index_worktree_limit {
        message = "the server of this repository keeps {limit} worktrees and holds {held}, and each has a read in progress",
        action = "retry once a read ends, or raise the limit with `rift config set server.workspaces <count>`",
        fields = {
            held: required(unsigned),
            limit: required(unsigned),
        },
    }

    index_worktree_unknown {
        message = "there is no worktree {worktree} in {project}. Available worktrees are:\n{worktrees}",
        action = "pass one of the listed worktree values, `.` for the main worktree, or a folder inside a worktree",
        fields = {
            project: required(path),
            worktree: required(string),
            worktrees: required(lines),
        },
    }

    mcp_hook_io_failed {
        message = "`rift mcp hook` could not read the Claude Code hook input or write its answer",
        action = "check that Claude Code runs the hook with its input on stdin, then retry the call",
        fields = {
            source: required(source),
        },
    }

    server_already_serving {
        message = "another rift server already serves this workspace",
        action = "connect to the listed server, or run `rift server stop` before serving again",
        fields = {
            detail: optional(string),
            listening: optional(string),
            pid: optional(pid),
        },
    }

    server_election_unreleased {
        message = "server stopped answering its port but still holds the election: process {pid}, waited {waited}",
        action = "retry `rift server stop`; if the refusal repeats, end the reported pid manually",
        fields = {
            pid: required(pid),
            waited: required(duration),
        },
    }

    server_holder_unknown {
        message = "a rift server holds this workspace's election and names no process to stop: waited {waited}",
        action = "retry `rift server stop`; if the refusal repeats, end this workspace's rift server process manually",
        fields = {
            waited: required(duration),
        },
    }

    server_logs_unavailable {
        message = "the workspace's recorded server logs could not be read",
        action = "ensure no other process holds the workspace metrics database exclusively and retry",
        fields = {
            detail: optional(string),
            operation: optional(string),
            source: optional(cause),
        },
    }

    server_spawn_failed {
        message = "the rift server process could not be started: {source}",
        action = "check that the rift binary is runnable, or run `rift server start --foreground` to serve in this process",
        fields = {
            operation: required(string),
            source: required(source),
        },
    }

    server_start_exited {
        message = "the spawned rift server exited before publishing its lock document: process {pid}",
        action = "run `rift server logs --level error` or `rift server start --foreground` to see the startup error. Outside a linked worktree, also check `.rift/server.stderr`",
        fields = {
            pid: required(pid),
        },
    }

    server_start_refused {
        message = "the rift server (process {pid}) exited before it was listening: {reported}",
        action = "correct what the server reported, then run `rift server start`; `rift server logs --level error` shows its own records",
        fields = {
            pid: required(pid),
            reported: required(string),
        },
    }

    server_start_timed_out {
        message = "the started rift server did not report serving within {waited}",
        action = "run `rift server start --foreground` to see the server's diagnostics on stderr",
        fields = {
            waited: required(duration),
        },
    }

    server_start_unpublished {
        message = "no rift server can be reached: a rift process holds this project, but {waited} passed without a readable server.json, the file that says how to reach its server",
        action = "run `rift server status` after a short delay; if it still says starting and no `rift index sync` is running, run `rift server stop`, then `rift server start`",
        fields = {
            waited: required(duration),
        },
    }

    server_stop_refused {
        message = "the server refused the stop request with status {status}",
        action = "retry `rift server stop`; if the refusal repeats, end the reported pid manually",
        fields = {
            detail: optional(string),
            status: required(unsigned),
        },
    }

    server_stop_request_failed {
        message = "the server stop request could not be delivered: {source}",
        action = "retry `rift server stop`; if the refusal repeats, end the reported pid manually",
        fields = {
            operation: required(string),
            source: required(source),
        },
    }

    server_stop_timed_out {
        message = "the server accepted the stop request but kept serving after {waited}",
        action = "retry `rift server stop`; if the refusal repeats, end the reported pid manually",
        fields = {
            detail: optional(string),
            listening: optional(string),
            pid: optional(pid),
            waited: required(duration),
        },
    }

    update_archive_contents_invalid {
        message = "release archive contents are invalid: expected exactly one binary, README.md, and LICENSE.md member",
        action = "retry `rift update`",
        fields = {},
    }

    update_archive_extraction_failed {
        message = "release archive could not be extracted",
        action = "retry `rift update`; if this persists the download may be corrupted",
        fields = {
            source: required(source),
        },
    }

    update_archive_file_inspection_failed {
        message = "downloaded release file at `{path}` could not be inspected: {source}",
        action = "retry `rift update`",
        fields = {
            path: required(path),
            source: required(source),
        },
    }

    update_archive_file_not_regular {
        message = "downloaded release file at `{path}` is not a regular file",
        action = "retry `rift update` or create an issue at https://github.com/volarized/rift/issues",
        fields = {
            path: required(path),
        },
    }

    update_archive_file_size_invalid {
        message = "downloaded release file at `{path}` has incorrect size of {size} bytes, expected between 1 and {bytes_max} bytes",
        action = "retry `rift update` or create an issue at https://github.com/volarized/rift/issues",
        fields = {
            bytes_max: required(unsigned),
            path: required(path),
            size: required(unsigned),
        },
    }

    update_archive_member_too_large {
        message = "release archive member is empty or exceeds {bytes_max} bytes",
        action = "retry `rift update`; if this persists the release may be malformed",
        fields = {
            bytes_max: required(unsigned),
        },
    }

    update_binary_invalid {
        message = "current Rift executable (invoked as `{invoked_as}`) could not be located: {source}",
        action = "reinstall Rift if the binary was moved or deleted",
        fields = {
            invoked_as: required(string),
            source: required(source),
        },
    }

    update_checksum_manifest_invalid {
        message = "release checksum manifest is invalid: expected `sha256sum`-format lines naming the release archive exactly once",
        action = "retry `rift update`",
        fields = {},
    }

    update_checksum_mismatch {
        message = "the downloaded release does not match its published checksum: expected {expected}, actual {actual}",
        action = "retry `rift update` and raise an issue at https://github.com/volarized/rift/issues if the mismatch repeats",
        fields = {
            actual: required(string),
            expected: required(string),
        },
    }

    update_checksum_read_failed {
        message = "release checksum could not be verified",
        action = "retry `rift update`",
        fields = {
            source: required(source),
        },
    }

    update_download_failed {
        message = "release download failed",
        action = "check network access to github.com and retry `rift update`",
        fields = {
            source: required(source),
        },
    }

    update_download_too_large {
        message = "release download was empty or exceeded {bytes_max} bytes",
        action = "retry `rift update`; if this persists the release assets may be malformed",
        fields = {
            bytes_max: required(unsigned),
        },
    }

    update_prerelease_unsupported {
        message = "release tag `{tag}` is a pre-release or build: only stable releases of the form `vMAJOR.MINOR.PATCH` are supported",
        action = "use a stable release tag of the form `vMAJOR.MINOR.PATCH`",
        fields = {
            tag: required(string),
        },
    }

    update_publish_copy_failed {
        message = "Rift update could not be published: copying the downloaded binary into `{path}` failed",
        action = "ensure the directory is writable and has free space, then retry `rift update`",
        fields = {
            cause: required(cause),
            path: required(path),
        },
    }

    update_publish_failed {
        message = "Rift update could not be published: {operation} `{path}` failed: {source}",
        action = "ensure the directory is writable and retry `rift update`",
        fields = {
            operation: required(string),
            path: required(path),
            source: required(source),
        },
    }

    update_publish_parent_missing {
        message = "current executable `{path}` has no parent directory",
        action = "install Rift in a regular directory before updating",
        fields = {
            path: required(path),
        },
    }

    update_publish_pending_cleanup {
        message = "another Rift update is pending cleanup at `{path}`",
        action = "retry after the previous Rift process exits, or delete the pending file",
        fields = {
            path: required(path),
        },
    }

    update_release_file_inspection_failed {
        message = "downloaded release file at `{path}` could not be inspected: {source}",
        action = "retry `rift update`",
        fields = {
            path: required(path),
            source: required(source),
        },
    }

    update_release_file_not_regular {
        message = "downloaded release file at `{path}` is not a regular file",
        action = "retry `rift update` or create an issue at https://github.com/volarized/rift/issues",
        fields = {
            path: required(path),
        },
    }

    update_release_file_size_invalid {
        message = "downloaded release file at `{path}` has incorrect size of {size} bytes, expected between 1 and {bytes_max} bytes",
        action = "retry `rift update` or create an issue at https://github.com/volarized/rift/issues",
        fields = {
            bytes_max: required(unsigned),
            path: required(path),
            size: required(unsigned),
        },
    }

    update_release_metadata_invalid {
        message = "latest release metadata is invalid",
        action = "retry `rift update` or check https://github.com/volarized/rift/releases",
        fields = {
            source: required(source),
        },
    }

    update_release_tag_invalid {
        message = "release tag `{tag}` is invalid: expected the form `vMAJOR.MINOR.PATCH`, such as `v0.0.2`",
        action = "use a stable release tag of the form `vMAJOR.MINOR.PATCH`",
        fields = {
            source: optional(source),
            tag: required(string),
        },
    }

    update_rollback_cleanup_failed {
        message = "cleanup of the old Rift binary at `{path}` failed: {source}",
        action = "delete the file manually",
        fields = {
            path: required(path),
            source: required(source),
        },
    }

    update_rollback_failed {
        message = "Rift update publish and rollback of `{path}` both failed",
        action = "reinstall Rift from an official release",
        fields = {
            path: required(path),
            source: required(source),
        },
    }

    update_staging_failed {
        message = "update staging directory could not be created under `{path}` ({space}): {source}",
        action = "ensure the directory is writable and has free space, then retry `rift update`",
        fields = {
            path: required(path),
            source: required(source),
            space: required(string),
        },
    }

    update_version_invalid {
        message = "installed Rift version `{raw}` at `{path}` is invalid: {source}",
        action = "reinstall Rift from an official release",
        fields = {
            path: required(path),
            raw: required(string),
            source: required(source),
        },
    }
}
