error_namespace! {
    server;

    context_address_worktree {
        message = "source address {address} names worktree {worktree}, but context {context} reads it in worktree {opened}",
        action = "pass the context of the answer the address comes from, or leave worktree out of the address, and resend the request",
        fields = {
            address: required(string),
            context: required(string),
            opened: required(string),
            worktree: required(string),
        },
    }

    context_invalid {
        message = "context is not key=value pairs joined by &: key {key}, violation {violation}",
        action = "correct the reported key and resend the request",
        fields = {
            key: required(string),
            violation: required(string),
        },
    }

    context_key_unknown {
        message = "context has no key {key}; the keys are {keys}",
        action = "name what to read with the keys worktree, revision, staged, package, project and profile, then resend the request",
        fields = {
            key: required(string),
            keys: required(string),
        },
    }

    context_profile_unknown {
        message = "context names profile {profile}, which rift.toml does not define; the profiles are {profiles}",
        action = "name a profile from the [profiles] table of rift.toml, or leave profile out, and resend the request",
        fields = {
            profile: required(string),
            profiles: required(string),
        },
    }

    context_project_folder_missing {
        message = "worktree {worktree} has no folder {folder}, which this project is read from",
        action = "name a worktree that has the folder and resend the request",
        fields = {
            folder: required(path),
            worktree: required(string),
        },
    }

    context_project_unknown {
        message = "There is no project {project} registered in rift.toml. {projects}",
        action = "leave project out for the served project, or name a registered one, and resend the request",
        fields = {
            project: required(string),
            projects: required(lines),
        },
    }

    context_required {
        message = "context is required: this repository has several worktrees. Pass the context of the worktree whose folder holds your working directory:\n\n{worktrees}",
        action = "pass one of the listed context values and resend the request",
        fields = {
            worktrees: required(lines),
        },
    }

    context_revision_range {
        message = "context revision {revision} is a range, not one commit",
        action = "pass one commit in revision; the change tool compares two contexts",
        fields = {
            revision: required(string),
        },
    }

    context_staged_with_revision {
        message = "context names staged=true and revision; the staged files and a commit are two places",
        action = "pass staged=true or revision, not both, and resend the request",
        fields = {},
    }

    context_worktree_unknown {
        message = "There is no worktree {worktree} in this repository. Available worktrees are:\n\n{worktrees}",
        action = "pass one of the listed context values and resend the request",
        fields = {
            worktree: required(string),
            worktrees: required(lines),
        },
    }

    read_cancelled {
        message = "workspace read was cancelled",
        action = "resend the request if the result is still needed",
        fields = {},
    }

    read_corrupt_publication {
        message = "publication failed validation during {operation}: {detail}",
        action = "report this failure through feedback",
        fields = {
            detail: required(string),
            operation: required(string),
        },
    }

    read_engine_answer {
        message = "the addressed content exists but its bytes cannot be served: operation {operation}, detail {detail}",
        action = "read the request again once the engine has read the served revision",
        fields = {
            detail: required(string),
            operation: required(string),
        },
    }

    read_exact_release {
        message = "release {release} is not indexed during {operation}",
        action = "index this release or select an indexed release",
        fields = {
            operation: required(string),
            release: required(string),
        },
    }

    read_flows_bound {
        message = "the walk from {from} to {to} stopped before it filled page {page}",
        action = "choose a `from` and a `to` that are closer together, or lower `max_results` or `page`",
        fields = {
            from: required(string),
            page: required(unsigned),
            to: required(string),
        },
    }

    read_history_outside_selection {
        message = "commit {revision} lies outside the kept history: {kept}",
        action = "read the history at a commit it keeps, or select more commits under `providers.history` in rift.toml",
        fields = {
            kept: required(string),
            revision: required(string),
        },
    }

    read_history_unanalyzed {
        message = "the history of commit {revision} could not be analyzed: {reason}",
        action = "remove the reported cause, or read the history at another commit",
        fields = {
            reason: required(string),
            revision: required(string),
        },
    }

    read_internal_bound {
        message = "result exceeds a bound no request argument controls during {operation}: {detail}",
        action = "report this failure through feedback",
        fields = {
            detail: required(string),
            operation: required(string),
        },
    }

    read_invalid {
        message = "the request does not match the documented form: field {field}, violation {violation}",
        action = "correct the reported field and resend the request",
        fields = {
            cause: optional(cause),
            field: required(string),
            violation: required(string),
        },
    }

    read_limit_exceeded {
        message = "{field} {observed} is above the limit {limit}",
        action = "lower `{field}` to {limit} or less and resend the request",
        fields = {
            field: required(string),
            limit: required(unsigned),
            observed: required(unsigned),
        },
    }

    read_manifest_ambiguous {
        message = "{detail}",
        action = "repair the listed manifests or grant read access, then retry",
        fields = {
            detail: required(string),
        },
    }

    read_manifest_unreadable {
        message = "{entry} {path} has a syntax error at line {line}",
        action = "repair that line, then retry",
        fields = {
            entry: required(string),
            line: required(unsigned),
            path: required(path),
        },
    }

    read_no_results {
        message = "no result exists during {operation}: {detail}",
        action = "use one of the closest names, or search for a symbol or source",
        fields = {
            detail: required(lines),
            operation: required(string),
        },
    }

    read_not_found {
        message = "requested source path does not exist: {path}",
        action = "search or list first, then retry with a path that answer returned",
        fields = {
            path: required(path),
        },
    }

    read_permission_denied {
        message = "{entry} {path} cannot be opened: {reason}",
        action = "give the user that runs Rift permission to open it, then retry",
        fields = {
            entry: required(string),
            path: required(path),
            reason: required(string),
        },
    }

    read_result_bound {
        message = "result exceeds its bound during {operation}",
        action = "lower `{argument}` and resend the request",
        fields = {
            argument: required(string),
            operation: required(string),
        },
    }

    read_revision_unserved {
        message = "the index does not serve the requested revision {revision}; it serves {served}",
        action = "resend the read without `revision`, or with the revision the latest answer reported",
        fields = {
            revision: required(string),
            served: required(string),
        },
    }

    read_selection {
        message = "selection does not match during {operation}: {detail}",
        action = "use a source returned for that symbol",
        fields = {
            detail: required(string),
            operation: required(string),
        },
    }

    read_source_changing {
        message = "source file is being changed: {path}",
        action = "repeat the read",
        fields = {
            path: required(path),
        },
    }

    read_source_conflict {
        message = "source is in conflict and has no staged version: {path}",
        action = "resolve the conflict and stage the file, or leave staged out to read the file on disk",
        fields = {
            path: required(path),
        },
    }

    read_source_excluded {
        message = "{path} cannot be read: {reason}",
        action = "name a file of the project, such as one `search` finds, and resend the request",
        fields = {
            path: required(path),
            reason: required(string),
        },
    }

    read_source_not_text {
        message = "source is not UTF-8 text: {path}",
        action = "read a file or a byte range that holds text",
        fields = {
            path: required(path),
        },
    }

    read_source_unavailable {
        message = "source is not available: {path}",
        action = "check the path, the range and the selectors of the address, then resend the request",
        fields = {
            path: required(path),
        },
    }

    read_storage {
        message = "workspace file operation failed: {operation}",
        action = "check filesystem permissions and free space, then retry",
        fields = {
            io: required(string),
            operation: required(string),
            path: required(path),
        },
    }

    read_symbol_not_found {
        message = "requested symbol has no declaration in the index: {fqdn}",
        action = "search first, then retry with an FQDN that answer returned",
        fields = {
            fqdn: required(string),
        },
    }

    read_task {
        message = "workspace read task failed: {operation}",
        action = "report this internal failure with its full context",
        fields = {
            detail: required(string),
            operation: required(string),
        },
    }

    read_text_only {
        message = "Rift reads {language} files as text only because no syntax provider is available for this language",
        action = "use search for their text, or sources with the address of a file",
        fields = {
            language: required(string),
        },
    }

    read_unavailable {
        message = "cannot complete {operation} now",
        action = "resend the same request after a short delay",
        fields = {
            detail: required(string),
            operation: required(string),
        },
    }

    read_unclaimed_extension {
        message = "no shipped syntax provider parses path extension {extension}",
        action = "address a path a shipped provider parses",
        fields = {
            extension: required(string),
        },
    }

    read_unsupported {
        message = "request uses unsupported capability {capability}",
        action = "adjust the request to a served capability, or configure a provider that serves it",
        fields = {
            capability: required(string),
        },
    }

    search_coverage_unavailable {
        message = "accepted facts do not cover {operation} in the captured selection",
        action = "supply a publication covering the requested selection, then retry",
        fields = {
            operation: required(string),
            view: optional(string),
        },
    }

    search_exact_release_unavailable {
        message = "exact release {release} has no accepted publication",
        action = "supply an accepted publication for the exact release, then retry",
        fields = {
            operation: required(string),
            release: required(string),
        },
    }
}
