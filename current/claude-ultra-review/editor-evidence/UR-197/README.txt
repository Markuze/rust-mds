UR-197 editor probes. Scratch copy of 57c30b3 only; no tracked file changed.
Apply probe.diff to a copy of HEAD, then run (offline, lock unchanged):
  cargo test --locked --offline -p osdc --test test_g0_objecter ultra_probe -- --test-threads=1
  cargo test --locked --offline -p monc --test ultra_probe_monitor_head
  cargo test --locked --offline -p monc --test ultra_probe_monitor_fixed
The diff adds tokio test-util to the osdc dev-dependencies. The build with
--locked succeeded, so the feature adds no package to Cargo.lock.

Results (objecter_probes.log, monc_probes.log, harness_timing.log):
- ultra_probe_head_laggy_test_with_450ms_stall: the HEAD body of
  laggy_ops_ping_and_time_out plus std::thread::sleep(450 ms) after op_n(1).
  FAILS: the op ends TimedOut and no PING is sent. tick() finishes timed-out
  ops (objecter.rs:1739-1749) before it pings laggy ops (:1753-1770).
- ultra_probe_fixed_ping_test_with_450ms_stall (op_timeout None, deadline
  poll) and ultra_probe_fixed_timeout_test_with_450ms_stall (op_timeout
  100 ms, 5 s outer bound): PASS under the same stall.
- ultra_probe_pool_listing_deadline_paused: the HEAD body of
  pool_listing_has_its_own_deadline_and_prunes_the_timed_out_op under
  #[tokio::test(start_paused = true)]. PASS in 0.5 ms real time (HEAD: 30 s).
- ultra_probe_monitor_head: test_g0_monitor.rs with a task that blocks the
  runtime for 700 ms after the 500 ms timer starts. FAILS at :243 with acks 0.
- ultra_probe_monitor_fixed: same stall, ack poll with a 10 s deadline. PASS.
- Harness test_g0_objecter with test-util on: 32 passed in 30.01 s; without
  the HEAD 30 s test: 31 passed in 0.48 s.
