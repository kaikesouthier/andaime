//! The script that names what is wrong with a page. Its parts are the files in `problems/`, one subject each, and
//! `measure.js` calls them one after the other. They are joined when Andaime is built: the browser gets one text,
//! and loads nothing.

/// One part, under the name of its file.
macro_rules! part {
    ($name:literal) => {
        concat!($name, ": ", include_str!(concat!("problems/", $name, ".js")), ",\n")
    };
}

/// The measuring.
pub(super) const PROBLEMS_JS: &str = concat!(
    "(",
    include_str!("problems/measure.js"),
    ")({\n",
    // What all of them share.
    part!("core"),
    part!("colors"),
    part!("boxes"),
    // The findings, in the order in which they are told.
    part!("screen"),
    part!("price"),
    part!("cut"),
    part!("tables"),
    part!("broken_words"),
    part!("overlap"),
    part!("pictures"),
    part!("words"),
    part!("browser_look"),
    part!("room"),
    part!("cards"),
    part!("card_rows"),
    part!("sections"),
    part!("twice"),
    part!("alignment"),
    part!("actions"),
    part!("fields"),
    part!("navigation"),
    part!("contrast"),
    part!("controls"),
    part!("links"),
    part!("reading"),
    part!("neighbours"),
    part!("lines"),
    part!("misplaced"),
    part!("errors"),
    "})",
);
