error_namespace! {
    search;


    graph_dataset_limit {
        message = "graph dataset needs {required} {bound}, exceeding accepted limit {limit}",
        action = "narrow the facts the dataset is built from below {limit} {bound} and retry",
        fields = {
            bound: required(string),
            limit: required(unsigned),
            required: required(unsigned),
        },
    }

    graph_identity_invalid {
        message = "graph fact identity {identity} is not an IRI of the form {expected}",
        action = "pass identities in their canonical wire form and retry",
        fields = {
            expected: required(string),
            identity: required(string),
        },
    }

    graph_limit_zero {
        message = "graph query bound {bound} is zero",
        action = "set every graph query bound above zero",
        fields = {
            bound: required(string),
        },
    }







    query_answer_limit {
        message = "SPARQL answer needs more than {limit} {bound}",
        action = "narrow the query with LIMIT or tighter patterns and resend the request",
        fields = {
            bound: required(string),
            limit: required(unsigned),
        },
    }

    query_cancelled {
        message = "SPARQL evaluation was cancelled",
        action = "resend the request",
        fields = {},
    }

    query_deadline_exceeded {
        message = "SPARQL evaluation exceeded its deadline of {timeout_ms} ms",
        action = "narrow the query with tighter patterns and resend the request",
        fields = {
            timeout_ms: required(unsigned),
        },
    }

    query_evaluation_failed {
        message = "SPARQL evaluation failed: {detail}",
        action = "correct the query and resend the request",
        fields = {
            detail: required(string),
            source: optional(source),
        },
    }

    query_feature_refused {
        message = "SPARQL query uses {feature}, which the read-only graph does not serve",
        action = "remove {feature} from the query and resend the request",
        fields = {
            feature: required(string),
        },
    }

    query_structure_limit {
        message = "SPARQL query holds {count} {bound}, exceeding accepted limit {limit}",
        action = "simplify the query below {limit} {bound} and resend the request",
        fields = {
            bound: required(string),
            count: required(unsigned),
            limit: required(unsigned),
        },
    }

    query_syntax_invalid {
        message = "SPARQL query does not parse: {detail}",
        action = "correct the SPARQL 1.2 query syntax at the reported position and resend the request",
        fields = {
            detail: required(string),
        },
    }

    query_too_large {
        message = "SPARQL query of {observed} bytes exceeds accepted limit {limit}",
        action = "shorten the query below {limit} bytes and resend the request",
        fields = {
            limit: required(unsigned),
            observed: required(unsigned),
        },
    }

    task_failed {
        message = "search task did not return",
        action = "retry search",
        fields = {
            source: optional(source),
        },
    }





}
