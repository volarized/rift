error_namespace! {
    server;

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

    context_project_unknown {
        message = "There is no project {project} registered in rift.toml. Registered projects are:\n\n{projects}",
        action = "pass one of the listed context values, or leave project out for the served project, and resend the request",
        fields = {
            project: required(string),
            projects: required(string),
        },
    }

    context_required {
        message = "context is required: this repository has several worktrees. Pass the context of the worktree whose folder holds your working directory:\n\n{worktrees}",
        action = "pass one of the listed context values and resend the request",
        fields = {
            worktrees: required(string),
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
            worktrees: required(string),
        },
    }

    read_cancelled {
        message = "workspace read was cancelled",
        action = "resend the request if the result is still needed",
        fields = {},
    }

    read_capacity_timeout {
        message = "workspace read waited too long for blocking capacity during {operation}",
        action = "resend the same request after a short delay",
        fields = {
            operation: required(string),
            timeout_ms: required(unsigned),
        },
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

    read_incomplete_analysis {
        message = "{fqdn} has no candidate, but some declarations of its language could not be analyzed, so its absence is not established during {operation}",
        action = "fix the source files the language analysis could not read, then resend the request",
        fields = {
            fqdn: required(string),
            operation: required(string),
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

    read_no_results {
        message = "no result exists during {operation}: {detail}",
        action = "use one of the closest names, or search for a symbol or source",
        fields = {
            detail: required(string),
            operation: required(string),
        },
    }

    read_not_found {
        message = "requested source path does not exist: {path}",
        action = "search or list first, then retry with a path that answer returned",
        fields = {
            path: required(string),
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

    read_source_unavailable {
        message = "claimed source path is not available in the index: {path}",
        action = "request the declaration without its body, or read a source-backed unit",
        fields = {
            path: required(string),
        },
    }

    read_storage {
        message = "workspace file operation failed: {operation}",
        action = "check filesystem permissions and free space, then retry",
        fields = {
            io: required(string),
            operation: required(string),
            path: required(string),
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

    read_unavailable {
        message = "workspace index is unavailable during {operation}",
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

    search_view_context {
        message = "captured view {view} belongs to another workspace or scope mapping",
        action = "use the matching workspace, scope mapping, and captured view",
        fields = {
            operation: required(string),
            view: required(string),
        },
    }

    search_view_expired {
        message = "captured view {view} expired or was removed",
        action = "capture a new view and resend the request with its key",
        fields = {
            operation: required(string),
            view: required(string),
        },
    }
}
