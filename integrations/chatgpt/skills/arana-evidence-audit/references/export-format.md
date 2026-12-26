# Arana export conventions

## `read_many` MCP result

Schema version `1` uses `ok`, `results` and `error`. A top-level `ok: true` means that the batch ran, not that all sources succeeded. Each result has `url`, `ok`, `items`, `error` and `truncated`. Missing fields are unknown, not false or zero. A successful source with no usable text is different from a failed source. Attribute evidence to its item URL when supplied, otherwise to the recorded source URL. A rejected batch (`ok: false`) does not establish the status of any source.

Example excerpt (illustrative, not a live result):

```json
{"schema_version":1,"ok":true,"results":[{"url":"https://example.com/","ok":true,"items":[{"url":"https://example.com/","text":"Example text"}],"error":null,"truncated":false},{"url":"https://example.org/","ok":false,"items":[],"error":{"code":"UPSTREAM_BROKEN"},"truncated":false}],"error":null}
```

Expected audit: the first source has one text item; the second failed. The second contributes no evidence either for or against the user's claim.

## `extract` CLI export

Look for `action: "extract"`, top-level `ok`, and `items`. The successful Obscura attempt records `matches`, `returned` and `adaptive_score`: direct selector matches and returned rows can differ because of limits or adaptive relocation. Item `raw` can carry `adaptive_score` and `truncated`; a numeric score is a relocation signal, not proof that two items have the same identity. A positive returned count with zero direct matches can be valid after relocation. If a field is absent, show “not recorded.” Compare the values actually exported rather than inferring what the underlying page contained.
