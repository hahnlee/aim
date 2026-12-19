import importlib.util
from pathlib import Path
import time
import unittest

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("boot_trace", ROOT / "tools/boot-trace.py")
boot_trace = importlib.util.module_from_spec(spec)
spec.loader.exec_module(boot_trace)

# init starts a service whose property ends init's wait; a worker thread
# waits for a stage another thread runs, then sets sys.boot_completed.
TRACE = "\n".join("\t".join(map(str, line)) for line in [
    (0, 1000, "init", "[early-init] start a", ""),
    (500, 500, "svc/a", "start pid 7", "lane:init"),
    (1000, 9000, "init", "wait", "property:a.ready=true"),
    (8000, 8000, "svc/a", "set a.ready=true", ""),
    (9000, 9800, "init", "[late-init] setprop b.ready 1", ""),
    (9600, 9600, "pack", "started", "lane:init"),
    (9700, 20000, "pack", "wait", "property:b.ready=1"),
    (20000, 40000, "pack", "package construction", ""),
    (12000, 12000, "boot", "agent attached", ""),
    (12000, 40500, "boot", "wait", "stage:package construction"),
    (40500, 50000, "boot", "finish booting", ""),
    (45000, 45000, "boot", "set sys.boot_completed=1", ""),
]) + "\n"


class CriticalPath(unittest.TestCase):
    def test_odsign_cache_removal_requires_matching_pid_and_art_directory(self):
        trace = boot_trace.Trace(boot_trace.parse(
            "0\t0\tsvc/odsign\tstart pid 7\tlane:init\n"
            "500000\t500000\tpid/9\tset sys.boot_completed=1\t\n"))
        line = ("1.987 7 7 I odsign : Removed 2 entries from "
                "/data/misc/apexdata/com.android.art/dalvik-cache")
        unrelated = [line.replace("7 7", "8 8"), line + "-other",
                     line.replace("2 entries", "0 entries")]
        self.assertIn("No matching", boot_trace.framework_summary(trace, unrelated)[0])
        self.assertEqual(boot_trace.framework_summary(trace, [line, line]),
                         ["odsign removed ART cache entries; check the next boot for regeneration"])

    def test_odsign_monotonic_markers_match_service_pid(self):
        trace = boot_trace.Trace(boot_trace.parse(
            "0\t0\tsvc/odsign\tstart pid 7\tlane:init\n"
            "500000\t500000\tpid/9\tset sys.boot_completed=1\t\n"))
        lines = [
            "1.990 7 7 I odsign : Trying to retrieve existing HMAC key...",
            "1.991 8 8 I odsign : Initialized Keystore key.",
            "1.995 7 7 I odsign : Existing keystore key not found or invalid, creating new key",
            "2.035 7 7 I odsign : Initialized Keystore key.",
            "2.105 7 7 I odsign : On-device signing done.",
        ]
        self.assertEqual(boot_trace.framework_summary(trace, lines), [
            "odsign key setup 45 ms", "odsign new keystore key to ready 40 ms",
            "odsign verification and signing 70 ms"])
        self.assertEqual(boot_trace.framework_summary(trace, lines[3:]),
                         ["odsign verification and signing 70 ms"])

    def test_data_phases_belong_to_the_reported_attach(self):
        trace = boot_trace.Trace(boot_trace.parse(
            "0\t500\tdata-phases\tmount\t\n"
            "500\t200500\tdata-attach\tdata image attach\t\n"
            "500\t10500\tdata-phases\ttemplate\t\n"
            "10500\t20500\tdata-phases\tprepare\t\n"
            "20500\t180500\tdata-phases\tdiskutil\t\n"
            "180500\t200500\tdata-phases\tmount\t\n"))
        self.assertEqual(boot_trace.data_summary(trace, 210000),
                         "DATA attach 200.0 ms, no recorded init wait "
                         "(template 10.0 ms, prepare 10.0 ms, diskutil 160.0 ms, mount 20.0 ms)")

    def test_data_worker_and_init_wait_are_separate(self):
        trace = boot_trace.Trace(boot_trace.parse(
            "500\t280500\tdata-attach\tdata image attach\t\n"
            "1000\t281000\tother\twait\tstage:data image attach\n"
            "2000\t281000\tinit\twait\tstage:other\n"
            "260500\t280600\tinit\twait\tstage:data image attach\n"))
        self.assertIsNone(boot_trace.data_summary(trace, 100000))
        self.assertEqual(boot_trace.data_summary(trace, 300000),
                         "DATA attach 280.0 ms, init waited 20.1 ms")

    def test_attachment_can_finish_before_init_needs_it(self):
        trace = boot_trace.Trace(boot_trace.parse(
            "0\t230000\tdata-attach\tdata image attach\t\n"))
        self.assertEqual(boot_trace.data_summary(trace, 300000),
                         "DATA attach 230.0 ms, no recorded init wait")

    def test_framework_phases_and_upgrade_work_belong_to_the_boot_writer(self):
        trace = boot_trace.Trace(boot_trace.parse(
            "1\t2\tpid/42\tset sys.boot_completed=1\t\n"))
        lines = [
            "10.001 142 10 I PackageManager: Build fingerprint changed",
            "10.002 42 10 I boot_progress_pms_start: 10002",
            "12-13 10:00:00.003  42  10 I boot_progress_pms_ready: 10228",
        ]
        summary = boot_trace.framework_summary(trace, lines + lines)
        self.assertEqual(summary, ["pms_start to pms_ready 226 ms"])
        lines.extend([
            "10.004 42 10 I PackageManager: Partitions fingerprint changed from a to b",
            "10.005 42 10 I PackageManager: Starting boot dexopt for reason boot-after-ota",
        ])
        self.assertEqual(boot_trace.framework_summary(trace, lines), [
            "Exclude from repeat boots (boot-after-ota, fingerprint changed)", *summary])
        self.assertIn("No matching", boot_trace.framework_summary(trace, [lines[0]])[0])

    def test_preload_uses_last_primary_zygote_before_boot_and_hands_off_to_server(self):
        trace = boot_trace.Trace(boot_trace.parse(
            "1\t1\tsvc/zygote\tstart pid 20\t\n"
            "2\t2\tsvc/zygote\tstart pid 21\t\n"
            "3\t3\tsvc/zygote_secondary\tstart pid 22\t\n"
            "4\t4\tpid/42\tset sys.boot_completed=1\t\n"
            "5\t5\tsvc/zygote\tstart pid 23\t\n"))
        lines = [f"10.000 {pid} 1 I boot_progress_preload_start: 10000"
                 for pid in (20, 22, 23, 42)] + [
            "10.001 21 1 I PackageManager: Build fingerprint changed",
            "10.002 21 1 I boot_progress_start: 10002",
            "10.082 21 1 I boot_progress_preload_start: 10082",
            "10.302 21 1 I boot_progress_preload_end: 10302",
            "10.303 21 1 I boot_progress_system_run: 10303",
            "10.390 42 1 I boot_progress_system_run: 10390",
            "10.480 42 1 I boot_progress_pms_start: 10480",
        ]
        self.assertEqual(boot_trace.framework_summary(trace, lines + lines), [
            "start to preload_start 80 ms", "preload_start to preload_end 220 ms",
            "preload_end to system_run 88 ms", "system_run to pms_start 90 ms"])
        self.assertIn("No matching", boot_trace.framework_summary(trace, lines[:6])[0])

    def test_role_interval_requires_adjacent_user_zero_callbacks_on_one_thread(self):
        trace = boot_trace.Trace(boot_trace.parse(
            "1\t2\tpid/42\tset sys.boot_completed=1\t\n"))
        prefix = "42 10 D SystemServerTimingAsync: ssm.onStartUser-0_"
        start = "10.993 " + prefix + "com.android.role.RoleService"
        end = "11.012 " + prefix + "com.android.server.supervision.SupervisionService$Lifecycle"
        summary = boot_trace.framework_summary
        self.assertEqual(summary(trace, [start, end] * 2),
                         ["user 0 RoleService to SupervisionService 19 ms"])
        for lines in ([start], [start, end.replace("42 10", "142 10")],
                      [start, end.replace("42 10", "42 11")],
                      [start, end.replace("User-0", "User-1")],
                      [start, end.replace("11.012", "10.992")],
                      [start, "10.999 " + prefix + "AnotherService", end]):
            self.assertIn("No matching", summary(trace, lines)[0])

    def test_the_path_follows_property_lane_and_stage_edges(self):
        trace = boot_trace.Trace(boot_trace.parse(TRACE))
        target = trace.latest_set("sys.boot_completed=1", float("inf"))
        steps = trace.critical_path(target)
        self.assertEqual([(lane, label) for _, _, lane, label in steps], [
            ("init", "[early-init] start a"),
            ("svc/a", "start pid 7 on lane:init"),
            ("svc/a", "(running)"),
            ("svc/a", "set a.ready=true"),
            ("init", "wait on property:a.ready=true"),
            ("init", "[late-init] setprop b.ready 1"),
            ("pack", "wait on property:b.ready=1"),
            ("pack", "package construction"),
            ("boot", "wait on stage:package construction"),
            ("boot", "finish booting"),
            ("boot", "set sys.boot_completed=1"),
        ])

    def test_the_steps_add_up_to_the_target_without_overlapping(self):
        trace = boot_trace.Trace(boot_trace.parse(TRACE))
        target = trace.latest_set("sys.boot_completed=1", float("inf"))
        steps = trace.critical_path(target)
        self.assertEqual(sum(end - start for start, end, *_ in steps), target.end)
        for (_, end, *_), (start, *_) in zip(steps, steps[1:]):
            self.assertEqual(end, start)
        # init's wait counts until svc/a set the property, then wakes.
        self.assertIn((8000, 9000, "init", "wait on property:a.ready=true"), steps)

    def test_twenty_thousand_events_take_well_under_a_second(self):
        lines = [f"{i * 10}\t{i * 10 + 5}\tinit\tcommand {i}\t" for i in range(20000)]
        lines.append("200000\t200000\tinit\tset done=1\t")
        trace = boot_trace.Trace(boot_trace.parse("\n".join(lines)))
        started = time.monotonic()
        steps = trace.critical_path(trace.latest_set("done=1", float("inf")))
        self.assertLess(time.monotonic() - started, 1)
        self.assertEqual(sum(end - start for start, end, *_ in steps), 200000)

    def test_a_wait_without_a_recorded_set_goes_on_along_its_lane(self):
        trace = boot_trace.Trace(boot_trace.parse(
            "0\t10\tx\tfirst\t\n10\t90\tx\twait\tproperty:never=1\n90\t90\tx\tset done=1\t\n"))
        steps = trace.critical_path(trace.latest_set("done=1", float("inf")))
        self.assertEqual([label for *_, label in steps],
                         ["first", "wait on property:never=1", "set done=1"])


if __name__ == "__main__":
    unittest.main()
