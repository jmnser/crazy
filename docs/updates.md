# Updates and rollback

```mermaid
sequenceDiagram
    participant C as crazy update
    participant I as crazy-init
    participant F as Firmware
    C->>I: PUT /api/update (slot archive, SHA-256)
    I->>I: unpack to b.new/, verify, rename to b/
    C->>I: POST /api/update/activate
    I->>I: state: trial = b, write tryboot.txt
    C->>I: POST /api/reboot
    I->>F: reboot "0 tryboot"
    F->>I: boot b/ once
    I->>I: services healthy for commit_after_secs?
    alt healthy
        I->>I: config.txt and state: committed = b
    else unhealthy for 5 min, or the boot fails
        I->>F: normal reboot
        F->>I: boot a/ from config.txt, state records b as failed
    end
```

## Trial boots

A trial slot is committed when every service with `restart = "always"` or `"on-failure"` is
running and no service restarted during the last check. One-shot services (`restart = "never"`)
must have exited with status 0. The check starts `commit_after_secs` (default 30) after boot.

`crazy update` waits until the device reports the new version as committed, or fails when the
device rolls back.

## Boards without `tryboot`

The Pi 3 and Zero 2 W firmware has no one-shot boot. On these boards activation points
`config.txt` at the new slot right away, and init counts trial boots in `crazy/state.toml`.
After two uncommitted boots, the third rolls back. Unhealthy services also roll back after
5 minutes.

The limit: a kernel that panics before init starts cannot roll back on these boards. Test
kernel changes on a device you can reach, and keep `panic=10` (set by default) so the board
at least keeps rebooting.

## State file

`crazy/state.toml` on the boot partition:

| Key | Meaning |
|-----|---------|
| `committed` | The slot known to work |
| `trial` | A slot that has not proven itself yet |
| `trial_boots` | Boots of the trial slot, counted on boards without `tryboot` |
| `last_failed` | The last slot that was rolled back, shown on the status page |
