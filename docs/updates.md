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
    I->>I: services healthy in 3 checks after commit_after_secs?
    alt healthy
        I->>I: config.txt and state: committed = b
    else not committed by trial_deadline_secs, or the boot fails
        I->>F: normal reboot
        F->>I: boot a/ from config.txt, state records b as failed
    end
```

## Trial boots

Init checks a trial slot every 5 s, starting `commit_after_secs` (default 30) after boot. It
commits the slot after three checks in a row where no service restarted, every service with
`restart = "always"` runs, and every other service runs or exited with status 0. A slot that is
not committed within `trial_deadline_secs` (default 300) after boot is rolled back. A
service stopped over the API during a trial blocks the commit unless it exited with status 0.

When a service exits, init kills what is left of its process group, so leftover children
cannot hold its port. Init also abandons a trial slot when it cannot read its config or start, and a trial kernel
that cannot mount the boot partition reboots so the firmware falls back.

`crazy update` waits until the device reports the new version as committed, or fails when the
device rolls back.

## Boards without `tryboot`

The Pi 3 and Zero 2 W firmware has no one-shot boot. On these boards activation points
`config.txt` at the new slot right away, and init counts trial boots in `crazy/state.toml`.
After two uncommitted boots, the third rolls back.

The limit: a kernel that panics before init starts, or that cannot mount the boot partition,
cannot roll back on these boards. Test kernel changes on a device you can reach, and keep
`panic=10` (set by default) so the board at least keeps rebooting.

## Power loss

FAT has no journal. Init replaces files through a synced temporary file and a rename, which
keeps the window for a power cut short but cannot close it. A cut during an update or a commit
can corrupt the boot partition. Keep power stable while `crazy update` runs.

## State file

`crazy/state.toml` on the boot partition:

| Key | Meaning |
|-----|---------|
| `committed` | The slot known to work |
| `trial` | A slot that has not proven itself yet |
| `trial_boots` | Boots of the trial slot, counted on boards without `tryboot` |
| `last_failed` | The last slot that was rolled back, shown on the status page until that slot commits |
