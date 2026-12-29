"""Joins the parts of the robot customer into one `robot.py`, in the order of `robot.rs`, as the build does.

To run its tests by hand, from the root of the repository:

    python3 crates/andaime-controller/src/run/prove/testdata/join_robot.py target/robot
    PYTHONPATH=target/robot python3 crates/andaime-controller/src/run/prove/testdata/robot_test.py
"""

import re
import sys
from pathlib import Path

prove = Path(__file__).resolve().parent.parent
parts = re.findall(r'include_str!\("(robot/\w+\.py)"\)', (prove / "robot.rs").read_text(encoding="utf-8"))
folder = Path(sys.argv[1])
folder.mkdir(parents=True, exist_ok=True)
(folder / "robot.py").write_bytes(b"\n\n".join((prove / part).read_bytes() for part in parts))
