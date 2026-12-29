//! Where the command line finds the controller.

use super::*;

#[test]
fn the_cli_dials_the_panels_own_address_or_loopback() {
    let dial = |s: &str| dial_addr(s.parse().unwrap()).to_string();
    assert_eq!(dial("0.0.0.0:7300"), "127.0.0.1:7300");
    assert_eq!(dial("[::]:7300"), "[::1]:7300");
    assert_eq!(dial("10.0.0.5:7300"), "10.0.0.5:7300", "audit 17: a panel bound to one address");
    assert_eq!(dial("[fd00::5]:7300"), "[fd00::5]:7300");
}
