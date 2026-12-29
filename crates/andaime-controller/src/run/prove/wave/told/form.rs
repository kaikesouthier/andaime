//! The form of a plan that code reads: how the product starts, and what its parts are.

use crate::run::prove::brief::RECIPE;

/// How the plan says how the product starts: code reads it.
pub(super) fn form_of_start() -> String {
    format!(
        r"## How it starts

How the whole product is built and started in a clean checkout, as one block. From the minute the plan is there, all
who write a test or build go by it at once, so say it once and completely, and nowhere else in another way.
{RECIPE}",
        RECIPE = RECIPE.replace("\n  ", "\n")
    )
}

/// How a plan in one file says what its parts are, and how a map does: code reads what the first slice needs.
pub(super) const FORM_OF_PARTS: &str = "## Parts

### Its name: `its-folder/`

What it does, what it gives the others and takes from them, so exactly that both sides can be built from it at once:
names, addresses, fields, the form of stored data.

First slice: what the first slice needs of this part, enough for one agent and one hour. Or: none.

### The next part, whose first slice several agents build beside each other: `another-folder/`

First slice: `another-folder/one/`: what the first of them builds there
First slice: `another-folder/two/`: what the second builds
";
pub(super) const FORM_OF_MAP: &str = "## Parts

| Part | Folder | Its file | First slice |
|---|---|---|---|
| What it is called, and what it does in a few words | `src/scan/` | `docs/parts/building/scan.md` | What the first \
                           slice needs of it, enough for one agent and one hour. Or: none |

Every folder that is built has one row, and every file in `docs/parts/` is named somewhere in the map.
";

/// What those parts of the form have to say. `map`: the plan is a map of parts.
pub(super) fn about_form(map: bool) -> String {
    let (line, first) = if map { ("row with a `First slice`", "row") } else { ("`First slice:` line", "line") };
    format!(
        "- `## How it starts`: the commands call scripts of the repository, which may not be there yet: whoever builds \
         the first part makes them. `start` has every program the product will have, each with a command that ends well \
         once it is ready, and `env` every setting: ports, addresses, and where the data is, below `$RUN`. `build` does \
         not use `$RUN`. A tool, a library or research has a `build` and no `start`, and where nothing is built `build` \
         is `true`. Outside services are not in it.\n- `## Parts`: as soon as the plan is there, one agent begins on \
         each {line}, all at the same time and none knowing the others, so no two share a folder. Together they are the \
         first slice: the thinnest thing that starts and does something real. The first such {first} is also the frame: \
         the files at the root, what `## How it starts` runs, and `ci.sh` with the project's quick checks. The more \
         that can truly be built apart, the more agents work.\n- Where people see pages, the look is a {first} of its \
         own, right after the frame: the palette, the shared parts with all their states, and a page that shows them. \
         It says what they are called, so all others build their pages from them at once, and none makes a colour, a \
         card or a button of its own.\n"
    )
}

/// What a plan is brought up to that does not say in that form how the product starts and what its parts are.
pub(in crate::run::prove::wave) fn lacks_form(map: bool) -> String {
    format!(
        "The plan does not say yet, in a form that code can read, how the product starts and what many agents can build \
         at the same time. Until it does, one agent works and the others wait. Add the two parts below, made of what \
         is decided already: put what the plan says about its parts now into the second, and keep the rest as it \
         is.\n\n{}\n````\n{}{}````",
        about_form(map),
        form_of_start(),
        if map { FORM_OF_MAP } else { FORM_OF_PARTS }
    )
}
