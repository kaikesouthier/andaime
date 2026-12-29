use super::*;

#[test]
fn only_smart_http_paths_are_served() {
    let get = Method::GET;
    let post = Method::POST;
    assert_eq!(
        smart_path(&get, "/p.git/info/refs", Some("service=git-upload-pack")).as_deref(),
        Some("/p.git/info/refs")
    );
    assert!(smart_path(&get, "/p.git/info/refs", Some("service=git-receive-pack")).is_some());
    assert!(smart_path(&post, "/p.git/git-receive-pack", None).is_some());
    assert!(smart_path(&get, "/p.git/info/refs", None).is_none(), "the dumb protocol is off");
    assert!(smart_path(&get, "/p.git/HEAD", None).is_none());
    assert!(smart_path(&get, "/p.git/objects/ab/cd", None).is_none());
    assert!(smart_path(&get, "/p.git/git-upload-pack", None).is_none(), "wrong method");
    assert!(smart_path(&post, "/../x.git/git-upload-pack", None).is_none());
    assert!(smart_path(&post, "/a/b.git/git-upload-pack", None).is_none());
}

#[tokio::test]
async fn the_cgi_head_gives_the_status_and_headers() {
    let text = b"Status: 403 Forbidden\r\nContent-Type: text/plain\r\nExpires: never\r\n\r\nbody";
    let mut r = BufReader::new(&text[..]);
    let (status, headers) = cgi_head(&mut r).await.unwrap();
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(headers["content-type"], "text/plain");
    let mut rest = String::new();
    r.read_to_string(&mut rest).await.unwrap();
    assert_eq!(rest, "body");
    let mut r = BufReader::new(&b"Content-Type: x\n\n"[..]);
    assert_eq!(cgi_head(&mut r).await.unwrap().0, StatusCode::OK);
    let mut r = BufReader::new(&b"Content-Type: x\n"[..]);
    assert!(cgi_head(&mut r).await.is_err(), "no blank line");
    let mut r = BufReader::new(&b"nonsense\n\n"[..]);
    assert!(cgi_head(&mut r).await.is_err());
}
