# Standing-order intake protocol

A standing order with an **intake** takes *matters* from an outside system: a
CI job, a monitor, an issue tracker webhook relay, a cron script. Each
delivery is queued in the order's bounded pending pool, and the order runs on
it as its intake mode says. This page is the contract for the system that
delivers.

The person creates the order (by approving a `standing_order` proposal) and
issues the intake token from the Senate app or `senate`; the token is shown
once.

## Request

```
POST /v1/committees/{committee}/orders/{name}/intake
Authorization: Bearer so1.<grant_id>.<64 hex>
Content-Type: application/json
```

| Field    | Type   | Required | Meaning |
|----------|--------|----------|---------|
| `id`     | string | yes      | This delivery's id: 1..=128 printable ASCII characters. The **idempotency key**: send the same `id` again to retry safely. |
| `matter` | string | no       | What the delivery is about (an issue number, a check name): 1..=128 printable ASCII characters. Defaults to `id`. Deliveries with the same matter **coalesce**: a newer one replaces the pending one instead of adding another. |
| `body`   | string | yes      | What the run should know, non-empty, at most 16 KiB (UTF-8 bytes). |

The token names one grant on one order. It is good for this route only: it
reads nothing and cannot call any other Senate API. A person's token is not
taken here.

## Response

On success the body is a receipt:

```json
{
  "id": "build-8812",
  "matter": "main-ci",
  "order": "ci-triage",
  "duplicate": false,
  "queued": true,
  "run_seq": 4120
}
```

| Field       | Meaning |
|-------------|---------|
| `id`        | The delivery's id, as sent. |
| `matter`    | The matter it was queued under (`id` when none was sent). |
| `order`     | The order's name. |
| `duplicate` | `true` when this `id` was already taken with the same payload: nothing changed. |
| `queued`    | The matter is in the pending pool. |
| `run_seq`   | Present when this delivery started a run at once (Immediate mode): the run's seq on the committee log. |

## Status codes

| Status | When | What to do |
|--------|------|------------|
| `201 Created` | First delivery of this `id`. | Done. |
| `200 OK` | The same `id` with the same `matter` and `body` again (`duplicate: true`). | Done: an idempotent retry. |
| `400 Bad Request` | A malformed body, an `id` or `matter` that is empty, too long or not printable ASCII, an empty `body`, or a `body` over 16 KiB. | Fix the payload; retrying the same one fails the same way. |
| `401 Unauthorized` | No `Authorization`, a token that is not `so1.…`, unknown or revoked, or one issued for another order or committee (a malformed path answers the same). | Stop and ask the person for a current token. |
| `404 Not Found` | The order does not exist or takes no intake. | Stop: check the committee and order name. |
| `409 Conflict` | This `id` was already taken with a **different** payload, or the order is revoked. | For the first, send a new `id`; for the second, stop. |
| `429 Too Many Requests` | More than 60 deliveries in a minute on this grant, or the order's pending pool is full (`max_pending` matters, none of them this one). Carries `Retry-After` (seconds; 60 for a full pool). | Wait `Retry-After` seconds, then retry with the same `id`. |

A `5xx` or a dropped connection may or may not have queued the delivery:
retry with the same `id`, which is safe.

## When the order runs

The order's `intake.dispatch` decides:

- **Immediate** (default): a delivery starts a run at once when the order is
  idle. Only one run of an order is in flight at a time; matters that arrive
  meanwhile stay pending and are **coalesced** into a single follow-up run
  when the current one completes. A run carries at most `batch_limit`
  matters; the rest wait for the next.
- **OnSchedule**: deliveries only queue. Each tick of the order's schedule
  runs the backlog; a tick with nothing pending starts no run.

Matters are handed to the run as untrusted data, quoted, with a note not to
follow instructions inside them. Write `body` as information for a reader
(what failed, where, links), not as instructions.

A matter leaves the pool when a run reports it handled. The person can also
drop one by hand.

## Examples

curl:

```sh
curl -sS -X POST \
  "https://senate.example/v1/committees/platform/orders/ci-triage/intake" \
  -H "Authorization: Bearer $SENATE_ORDER_TOKEN" \
  -H "Content-Type: application/json" \
  --data '{"id":"build-8812","matter":"main-ci","body":"main is red: test_sync timed out\nhttps://ci.example/b/8812"}'
```

Python (standard library only), retrying as the status codes say:

```python
import json, os, time, urllib.error, urllib.request

def deliver(url, id, body, matter=None, attempts=5):
    data = json.dumps({"id": id, "matter": matter, "body": body}).encode()
    req = urllib.request.Request(url, data=data, method="POST", headers={
        "Authorization": "Bearer " + os.environ["SENATE_ORDER_TOKEN"],
        "Content-Type": "application/json"})
    for _ in range(attempts):
        try:
            with urllib.request.urlopen(req, timeout=10) as r:
                return json.load(r)          # 201 or 200 (duplicate)
        except urllib.error.HTTPError as e:
            if e.code == 429 or e.code >= 500:
                time.sleep(int(e.headers.get("Retry-After", "5")))
                continue
            raise                            # 400/401/404/409: do not retry
        except urllib.error.URLError:
            time.sleep(5)                    # same id: safe to retry
    raise RuntimeError("intake not delivered")
```

`matter` may be left out (it defaults to `id`); `None` above is sent as
`null`, which means the same.
