//! The robot customer that lies beside every test. Its parts are the files in `robot/`, one subject each. Where it is
//! used it is one file, which a test imports and its writer reads from top to bottom as its documentation: so the order
//! of the parts is the order in which it is read, and they are joined when Andaime is built.
//!
//! `testdata/join_robot.py` joins them for whoever runs its tests by hand.

/// The file every proof finds beside its own.
pub(super) const ROBOT: &str = "robot.py";
/// What is in it. Two empty lines stand between the parts, as between all things at the top of a Python file.
pub(super) const ROBOT_TEXT: &str = concat!(
    include_str!("robot/about.py"),
    "\n\n",
    include_str!("robot/values.py"),
    "\n\n",
    include_str!("robot/talks.py"),
    "\n\n",
    include_str!("robot/programs.py"),
    "\n\n",
    include_str!("robot/fields.py"),
    "\n\n",
    include_str!("robot/html.py"),
    "\n\n",
    include_str!("robot/page.py"),
    "\n\n",
    include_str!("robot/browser.py"),
    "\n\n",
    include_str!("robot/forms.py"),
    "\n\n",
    include_str!("robot/around.py"),
    "\n\n",
    include_str!("robot/steps.py"),
);
