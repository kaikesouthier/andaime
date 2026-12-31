"""How the robot customer measures the programs that a test runs."""

import os
import subprocess
import sys
import time
import unittest
import unittest.mock

os.environ.setdefault("SITE_URL", "http://127.0.0.1:1")
import robot  # noqa: E402  (it reads where the product is when it is imported)
from robot import Stuck, Wrong, holds_mb, measure  # noqa: E402

SEEN_HERE = os.path.isdir("/proc")
TAKES = "import time; held = bytearray({mb} * 1024 * 1024); print('has it', flush=True); time.sleep({secs})"


def takes(mb, secs=0.3):
    return [sys.executable, "-c", TAKES.format(mb=mb, secs=secs)]


def starts(command):
    """A program that does nothing but start another one and wait for it."""
    return [sys.executable, "-c", f"import subprocess, sys; sys.exit(subprocess.run({command!r}).returncode)"]


class MeasureTest(unittest.TestCase):
    def test_says_how_it_ended_and_what_it_printed(self):
        ran = measure([sys.executable, "-c", "import sys; print('found 3'); sys.exit('and no more')"], 30)
        self.assertEqual((ran.code, ran.out.strip(), ran.err.strip()), (1, "found 3", "and no more"))
        self.assertGreater(ran.secs, 0)
        late = [sys.executable, "-c", "import time, os; time.sleep(0.4); print(os.environ['TIDE'])"]
        ran = measure(late, 30, env={**os.environ, "TIDE": "high"})
        self.assertEqual((ran.code, ran.out.strip()), (0, "high"))
        self.assertGreater(ran.secs, 0.4)

    def test_what_it_printed_is_told_when_the_step_does_not_work(self):
        robot._ran.clear()
        measure([sys.executable, "-c", "print('Critical: /empty has no words')"], 30)
        self.assertEqual(robot._ran[-1].lines(), ["Critical: /empty has no words"])
        self.assertTrue(robot._ran[-1].kept)

    @unittest.skipUnless(SEEN_HERE, "there is no /proc here")
    def test_sees_the_most_memory_that_it_and_its_programs_held(self):
        # Seen live: four versions of one test measured something else. Three took the most of any program before, and
        # the fourth looked when the program had ended: it saw nothing, and was content with that.
        measure(takes(300), 30)
        self.assertLess(measure(takes(100), 30).peak_mb, 200)
        for command in [takes(100), starts(takes(100))]:
            self.assertGreater(measure(command, 30).peak_mb, 100)
        both = f"import subprocess; [p.wait() for p in [subprocess.Popen({takes(100, 1)!r}) for _ in range(2)]]"
        self.assertGreater(measure([sys.executable, "-c", both], 30).peak_mb, 200)

    @unittest.skipUnless(SEEN_HERE, "there is no /proc here")
    def test_sees_what_a_running_program_holds(self):
        with subprocess.Popen(starts(takes(100, 60)), stdout=subprocess.PIPE, text=True) as child:
            self.assertEqual(child.stdout.readline(), "has it\n")
            self.assertTrue(100 < holds_mb(child.pid) < 200, holds_mb(child.pid))
            robot._end(child)
        with self.assertRaises(Stuck):
            holds_mb(child.pid)

    def test_what_cannot_be_seen_is_never_little(self):
        with unittest.mock.patch.object(robot, "_family", return_value=set()):
            ran = measure(takes(1), 30)
        self.assertEqual(ran.code, 0)
        with self.assertRaisesRegex(Stuck, "could not be seen"):
            _ = ran.peak_mb

    def test_one_that_does_not_end_is_wrong_and_nothing_of_it_stays(self):
        began = time.monotonic()
        with self.assertRaisesRegex(Wrong, "did not end within 1 s"):
            measure(starts(takes(1, 60)), 1)
        self.assertLess(time.monotonic() - began, 20)
        if SEEN_HERE:
            left = [pid for pid in os.listdir("/proc") if pid.isdigit() and "time.sleep(60)" in robot._reads(pid, "cmdline")]
            self.assertEqual(left, [])


if __name__ == "__main__":
    unittest.main()
