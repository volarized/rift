error_namespace! {
    history_store;

    busy {
        message = "history store database stayed busy: {operation}: another Rift process held its write lock past {wait_ms} ms",
        action = "retry after the other Rift process writing this repository's index finishes",
        fields = {
            operation: required(string),
            wait_ms: required(unsigned),
        },
    }

    database {
        message = "history store database operation failed: {operation}: {detail}",
        action = "check the history store database and retry",
        fields = {
            detail: required(source),
            operation: required(string),
        },
    }

    folder {
        message = "history store folder operation failed: {operation} {path}: {detail}",
        action = "check the history store path and permissions",
        fields = {
            detail: required(source),
            operation: required(string),
            path: required(path),
        },
    }

    lock_unstable {
        message = "history store live lock changed during {attempts} attempts: {path}",
        action = "retry after concurrent history store cleanup finishes",
        fields = {
            attempts: required(unsigned),
            path: required(path),
        },
    }
}
