error_namespace! {
    history;

    blob_too_large {
        message = "committed file {path} has {size} bytes, above accepted limit {bytes_max}",
        action = "use a revision with a smaller file",
        fields = {
            bytes_max: required(unsigned),
            path: required(path),
            size: required(unsigned),
        },
    }

    object_format {
        message = "Rift does not read repositories with the SHA-256 object format",
        action = "omit `revision` to read the live files",
        fields = {},
    }

    reference_format {
        message = "Rift does not read commits in the reftable reference format; migrate references with `git refs migrate --ref-format=files`",
        action = "read the live files or migrate references",
        fields = {},
    }

    revision_not_commit {
        message = "revision {rev} resolves to {resolved_kind}, not a commit",
        action = "use a revision that names a commit",
        fields = {
            requires: required(string),
            resolved_kind: required(string),
            rev: required(string),
        },
    }

    revision_unknown {
        message = "revision does not resolve: {rev}",
        action = "use a branch, tag, or commit id this repository resolves",
        fields = {
            requires: required(string),
            rev: required(string),
        },
    }

    storage {
        message = "repository storage failed during {operation}: {detail}",
        action = "check repository storage and retry",
        fields = {
            detail: required(string),
            operation: required(string),
        },
    }



    unversioned {
        message = "workspace has no git repository: {workspace}",
        action = "run `git init`, or omit `revision` to read current tree",
        fields = {
            requires: required(string),
            workspace: required(path),
        },
    }
}
