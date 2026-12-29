use super::{Account, told};

fn account(name: &str, at_work: u32, places: u32, pools: &[&str]) -> Account {
    Account { name: name.into(), at_work, places, pools: pools.iter().map(|p| (*p).to_owned()).collect() }
}

/// Seen live: three pools of one account showed "0/30 streams in use", and the overseer asked the owner over and over
/// to move work onto the 60 places that were none.
#[test]
fn pools_that_share_an_account_are_told_as_one() {
    let both = ["bulk", "thinking"];
    let text = told(&[account("a-1", 15, 15, &both), account("a-2", 14, 15, &both), account("b", 0, 4, &["spare"])]);
    assert!(
        text.contains(
            "- Behind `bulk`, `thinking`: `a-1` gives 15 of at most 15 answers at once; `a-2` gives 14 of at most 15 \
             answers at once. These pools share that: a free stream in one of them is no free place"
        ),
        "{text}"
    );
    assert!(text.contains("- Behind `spare`: `b` gives 0 of at most 4 answers at once.\n"), "{text}");
    assert_eq!(text.matches("found from what it refuses").count(), 1, "{text}");
}

#[test]
fn without_accounts_nothing_is_said() {
    assert_eq!(told(&[]), "");
}
