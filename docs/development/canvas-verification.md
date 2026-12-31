# Canvas verification

The following checks exercise the Core candidate on Linux x86-64. Run the isolated provider scenarios with synthetic local profiles. Record commercial sign-in and physical-device results separately in the distribution qualification.

| Scenario | Revision | Observation |
| --- | --- | --- |
| Task, editor and pinned run | `9b51a64` | All 13 managed-pattern scenarios passed. They cover review cancellation, stale consent, a four-node graph, task selection, durable questions, retry and cancellation. |
| Three native agent threads | `e1d64aa` | The real daemon admitted six turns and completed one correction with three threads and zero agent PTYs. A second run restarted the daemon and completed with the same counts. Both runs used controlled ACP providers. |
| Approval, cursor and artifacts | `e1d64aa` | The native run map advanced to cursor 22, reported the pending approval and returned two outputs from the lead. A cancelled attempt retained its identity across restart and produced no evidence. |
| Restart before the first process | `7ff0695` | The accepted turn resumed after restart. The cancellation variant closed it before launching a provider. |
| Authorized paired dispatch | `0407c1a` | Three CLI integration tests used real daemons, network helpers and temporary accounts on loopback. They exercised destination quota, a pinned revision, one remote holder, lost acknowledgement, scoped result return, cancellation and offline conflict review. |

## Reproduce the Core cases

Build both binaries in the same Cargo target directory so that the CLI test finds its network helper. The paired fixtures require Git, Python 3, a POSIX shell, coreutils (including `seq`) and a reachable loopback interface.

```sh
cargo build --locked -p poimen-cli -p poimen-netd --bins
python3 tests/integration/managed_patterns.py target/debug/poimen
for scenario in normal observe restart parked parked-cancel; do
    python3 tests/flows/native_threads.py target/debug/poimen "$scenario" || exit 1
done
cargo test --locked -p poimen-cli --test remote_delegation -- --test-threads=1
```

## Product and performance evidence

The benchmark repository retains raw repetitions, process-tree RSS, cgroup peaks and PTY results. The LowMem report records the fixed-budget rejection alongside a sustained trace that can safely admit the active tool. Dist records the component tuple, packaging profile and archive digest for installed runs. [Canvas benchmarks](https://github.com/poimEngine/poimen-bench/pull/16) · [LowMem pressure qualification](https://github.com/poimEngine/poimen-lowmem/pull/61) · [Installed product qualification](https://github.com/poimEngine/poimen-dist/pull/60)
