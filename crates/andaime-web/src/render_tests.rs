use super::*;

fn base() -> Url {
    Url::parse("https://docs.example.org/guide/start.html").unwrap()
}

#[test]
fn whitespace_is_collapsed_and_invisible_characters_dropped() {
    assert_eq!(collapse("  a \n\t b\u{200b}c\u{ad}  "), "a bc");
}

#[test]
fn links_are_numbered_once_and_resolved() {
    let r = render_html(
        r##"<p>See <a href="../api/">the API</a>, <a href="https://x.org/a#b">x</a> and
            <a href="../api/">again</a>. <a href="#top">Top</a> <a href="mailto:a@b">mail</a>
            <a href="javascript:void(0)">js</a> <a href="/img"></a></p>"##,
        &base(),
    );
    assert_eq!(r.links, ["https://docs.example.org/api/", "https://x.org/a#b"]);
    assert_eq!(r.text, "See the API [1], x [2] and again [1]. Top mail js");
}

#[test]
fn a_base_element_changes_where_links_lead() {
    let r = render_html(r#"<head><base href="https://cdn.example.net/v2/"></head><a href="p">p</a>"#, &base());
    assert_eq!(r.links, ["https://cdn.example.net/v2/p"]);
}

#[test]
fn hidden_things_are_left_out() {
    let r = render_html(
        r#"<p>shown</p><p hidden>a</p><div style="display: none">b</div><script>c</script><style>d</style>
            <noscript>e</noscript><template>f</template><p data-andaime-hidden>g</p><dialog>h</dialog>
            <select><option>i</option></select><input value="j"><svg><text>k</text></svg>"#,
        &base(),
    );
    assert_eq!(r.text, "shown");
}

#[test]
fn main_content_is_preferred_when_it_holds_text() {
    let long = "word ".repeat(60);
    let html = format!("<nav>Menu</nav><main><h1>Title</h1><p>{long}</p></main><footer>Foot</footer>");
    let r = render_html(&html, &base());
    assert!(r.main_only);
    assert!(r.text.starts_with("# Title") && !r.text.contains("Menu") && !r.text.contains("Foot"));
    let r = render_html("<nav>Menu</nav><main><p>short</p></main>", &base());
    assert!(!r.main_only);
    assert!(r.text.contains("Menu"));
}

#[test]
fn the_title_falls_back_to_the_first_heading() {
    assert_eq!(render_html("<title> A\n page </title><h1>H</h1>", &base()).title, "A page");
    assert_eq!(render_html("<h1>The <b>heading</b></h1>", &base()).title, "The heading");
}
