# HTTP API

Every request needs the access token as `Authorization: Bearer <token>`, or as the password of
HTTP Basic auth.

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
