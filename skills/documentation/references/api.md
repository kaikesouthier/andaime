# Describing an HTTP API

How an API should be built stands in `backend`. This page is about describing one that exists.

## Order of work

1. List the routes from the router or the folder of handlers, with method. Compare with the page in both directions.
2. For each route open the handler and note: who may call it, path, query and body fields with type, limit and default,
   what is required, each `return` and each error with its status and body.
3. Call it in the sandbox: once good, once for each error a caller can cause. Copy the answers.
4. Write the request and the answer as two separate things, even if they look alike. Common faults: the request takes
   `ssh_keys` and the answer gives a count; the answer has fields such as `created_at` that no request takes.
5. Run the script below for each answer.

Is the description generated from the code? Then change the types and annotations, generate it, and read the result.
Generated is not the same as true: see "FastAPI" below.

## What each route needs

- Method and path, one sentence on what it does, and what it changes that the caller does not see (a mail, a charge).
- Who may call it, and the answer to a stranger.
- Fields: name exactly as sent, type, unit (`amount_cents`, seconds or milliseconds), limits, default when left out. Say
  what null means and whether a field can be missing; these are two different things.
- Errors: the fixed code, when it comes, and what the caller can do. Not only 200 and 500.
- One request that can be copied and the real answer to it. Lists: how paging works and the largest page. Calls that
  start work: where to ask for the state, and how it ends.
- Can it be sent twice without harm? Say so for each call that creates or charges.

## Does the answer fit the description?

A closed schema (`additionalProperties: false`) that forgets a field makes every real answer invalid. An open one hides
the missing field. If the project already compares answers with the description in its tests, use that. Otherwise this
script prints both, and also wrong types and missing required fields. No output means that they agree. It reads JSON and
follows `$ref`, `allOf`, `anyOf`, `oneOf` and both forms of null, but not limits, formats or enums. Required fields inside
a choice (`anyOf`, `oneOf`) are not checked. A YAML file is converted first (needs PyYAML):
`python3 -c 'import json,sys,yaml; json.dump(yaml.safe_load(sys.stdin), sys.stdout, default=str)' < openapi.yaml`

```python
# curl -s "$URL/servers" | python3 /tmp/fields.py openapi.json GET /servers 200
import json, sys
doc = json.load(open(sys.argv[1], encoding="utf-8"))
method, path, status = sys.argv[2].lower(), sys.argv[3], sys.argv[4]
KIND = {dict: "object", list: "array", str: "string", bool: "boolean", int: "integer", float: "number", type(None): "null"}

def follow(s):
    while "$ref" in s:
        node = doc
        for key in s["$ref"][2:].split("/"):
            node = node[key.replace("~1", "/").replace("~0", "~")]
        s = {**node, **{k: v for k, v in s.items() if k != "$ref"}}
    return s

def parts(s, sure=True):  # the schema with all it is made of; sure: not one of several choices
    s = follow(s) if isinstance(s, dict) else {}
    yield s, sure
    for word in ("allOf", "anyOf", "oneOf"):
        for sub in s.get(word, []):
            yield from parts(sub, sure and word == "allOf")

def check(value, schema, at):
    all_, kinds, props, need, more, kind = list(parts(schema)), set(), {}, set(), None, KIND[type(value)]
    for p, sure in all_:
        t = p.get("type", [])
        kinds |= ({t} if isinstance(t, str) else set(t)) | ({"null"} if p.get("nullable") else set())
        props |= p.get("properties", {})
        need |= set(p.get("required", [])) if sure else set()
        more = p.get("additionalProperties") or more
    if kinds and kind not in kinds and not (kind == "integer" and "number" in kinds):
        print(f"{at}: is {kind}, documented as {sorted(kinds)}")
    if kind == "object":
        for name in sorted(need - set(value)):
            print(f"{at}.{name}: required, but not in the answer")
        for name, v in value.items():
            if name in props or isinstance(more, dict):
                check(v, props.get(name, more), f"{at}.{name}")
            else:
                print(f"{at}.{name}: in the answer, not documented")
    if kind == "array":
        items = next((p["items"] for p, _ in all_ if "items" in p), {})
        for v in value:
            check(v, items, at + "[]")

content = follow(doc["paths"][path][method]["responses"][status])["content"]
check(json.load(sys.stdin), next(m["schema"] for k, m in content.items() if "json" in k), "answer")
```

Fill the test data first: an empty list and a record without optional values prove nothing.

## Traps of OpenAPI

- Look at the version in the first line. 3.0: `nullable: true`. From 3.1 on: `type: [string, "null"]`, and `nullable` no
  longer exists. `exclusiveMinimum` is true or false in 3.0 and the number itself from 3.1 on. 3.2 is the newest (2026).
  Do not raise the version on the way: generators and checkers in the project may not read it.
- `additionalProperties: false` sees only the properties beside it, not those that come through `allOf`, so a combined
  schema rejects its own fields. From 3.1 on use `unevaluatedProperties: false` on the outside. In 3.0 leave it open.
- Without `required` every field is optional, and generated clients treat it so. List what is always there.
- A path parameter always has `required: true`, and its name is the one in the braces.
- Header parameters called `Accept`, `Content-Type` or `Authorization` are ignored. Sign-in goes into `security`.
- `security` on a route replaces the one at the top. A public route needs `security: []`.
- In YAML write status codes in quotes: `"200"`.
- `example` and `examples` in the same place exclude each other. An example is copied from a real answer.
- FastAPI (2026) documents 422 with its own error body for each route with parameters or a body, even when your handler
  sends another status or form. It leaves that out when `responses` of the route declares `422`, `4XX` or `default`.

Sources (read 2026): spec.openapis.org/oas/v3.0.4.html and v3.2.1.html, learn.openapis.org/upgrading/v3.0-to-v3.1.html,
json-schema.org/understanding-json-schema/reference/object, github.com/fastapi/fastapi (fastapi/openapi/utils.py)
