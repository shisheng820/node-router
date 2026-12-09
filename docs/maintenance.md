# SDK removal and recovery

`node-router uninstall <exact-version>` either leaves the original version selectable
(if retirement fails), or atomically moves the entire SDK out of the selectable list.
Its result is one of:

* **Uninstalled** (exit 0): retired files have been removed.
* **Uninstalled … (pending cleanup)** (exit 0): routing no longer selects it but
  Windows refused to remove all retired files. The exact path and OS error are
  printed. Close programs using those files and retry cleanup; access denied can
  also mean permissions or antivirus activity, not necessarily a running Node.
* **Refused / failed** (exit 1): the SDK was not retired. Without `--force`, the
  last installed match of either the persisted `<root>/default` or this shell's
  `NODE_ROUTE_DEFAULT` is protected, even when one hides the other. Invalid specs
  and already unmatched defaults do not block unrelated removals. If a valid LTS
  spec cannot be checked because the local index is unavailable, refresh first.
  Force reports affected settings but doesn't rewrite them.

`node-router gc --dry-run` lists a read-only snapshot of candidate paths. It creates
no locks or directories. `node-router gc` skips busy versions, cleans matching
router-generated staging names under `<root>/versions`, and reports counts and
any failures. A failure returns exit 1; busy transactions are skipped, not
interrupted. Repeat once handles have been released. Read-only/ACL-protected
files that the OS still refuses are reported, never forcibly unlocked. Regular
SDK directories, repair backups, foreign names, and directory-link targets are
not collected. No background service or cleanup runs on shim startup.

Management lock order is version first, then the shared selection lock
(`locks/default.lock`). Default-file writes, SDK publication and retirement
participate; the uninstall default check and rename occur in the same critical
section. Downloads, bulk deletion and normal shim resolution do not take that
shared lock.
