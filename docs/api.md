# HTTP API

Every request needs the access token as `Authorization: Bearer <token>`, or as the password of
HTTP Basic auth. The exception is `POST /api/pair`.

| Method and path | Purpose |
|-----------------|---------|
| `GET /` | Status page |
| `GET /api/status` | Status as JSON ([`Status`](../crates/crazy-core/src/api.rs)) |
| `GET /api/logs` | Init log |
| `GET /api/services/{name}/logs` | Service log |
| `POST /api/services/{name}/{start,stop,restart}` | Control a service |
| `PUT /api/update` | Upload a slot archive into the inactive slot, with header `x-crazy-sha256` |
| `POST /api/update/activate` | Boot the uploaded slot as a trial on the next reboot |
| `POST /api/reboot` | Reboot |
| `POST /api/poweroff` | Power off |
| `GET /metrics` | Prometheus metrics |
| `POST /api/pair` | Set the token of a device without one: JSON [`PairRequest`](../crates/crazy-core/src/api.rs) with the code from its console and the token's SHA-256. `403` for a wrong code, `429` while the client waits after one (up to a minute, longer while many clients wait), `400` for a malformed hash or invalid JSON, `413`, `415` or `422` for another malformed request, `403` also for a cross-origin request, `409` once paired |
