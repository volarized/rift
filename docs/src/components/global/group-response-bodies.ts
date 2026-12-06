type RecordValue = Record<string, unknown>;

function isRecord(value: unknown): value is RecordValue {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** Compare response definitions without depending on object property order. */
function responseKey(value: unknown): string {
  return JSON.stringify(value, (_key, item) =>
    isRecord(item)
      ? Object.fromEntries(Object.entries(item).sort(([a], [b]) => a.localeCompare(b)))
      : item,
  );
}

function groupResponses(responses: RecordValue): RecordValue {
  const groups = new Map<string, [string, RecordValue][]>();
  const result = { ...responses };
  for (const [code, response] of Object.entries(responses)) {
    // Group only errors; keep references and responses without schemas as authored.
    if (!/^[45]\d{2}$/.test(code) || !isRecord(response)) continue;
    if (!isRecord(response.content)) continue;
    const mediaTypes = Object.entries(response.content);
    if (
      !mediaTypes.length ||
      mediaTypes.some(([, media]) => !isRecord(media) || !("schema" in media))
    ) {
      continue;
    }
    const { description: _description, ...definition } = response;
    const key = responseKey(definition);
    const group = groups.get(key) ?? [];
    group.push([code, response]);
    groups.set(key, group);
  }
  for (const group of groups.values()) {
    if (group.length < 2) continue;
    group.sort(([a], [b]) => a.localeCompare(b));
    const [firstCode, firstResponse] = group[0];
    for (const [status] of group) delete result[status];
    const codes = group.map(([status]) => status).join(", ");
    result[firstCode] = {
      ...firstResponse,
      summary: codes,
      description: `${codes}: shared response body.\n\n${group
        .map(([status, response]) => `${status}: ${response.description ?? ""}`)
        .join("\n\n")}`,
    };
  }
  return result;
}

/** Group equal error responses, except descriptions, in the page's OpenAPI copy. */
export function groupResponseBodies(document: RecordValue): RecordValue {
  if (!isRecord(document.paths)) return document;
  return {
    ...document,
    paths: Object.fromEntries(
      Object.entries(document.paths).map(([path, item]) => [
        path,
        isRecord(item)
          ? Object.fromEntries(
              Object.entries(item).map(([method, operation]) => [
                method,
                /^(get|put|post|delete|options|head|patch|trace)$/.test(method) &&
                isRecord(operation) &&
                isRecord(operation.responses)
                  ? { ...operation, responses: groupResponses(operation.responses) }
                  : operation,
              ]),
            )
          : item,
      ]),
    ),
  };
}
