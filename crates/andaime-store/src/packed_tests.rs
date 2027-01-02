use super::packed::pack;
use super::*;
use crate::Sql;
use crate::testing::store;
use crate::workers::tests::enrolled;
use rusqlite::params;
use serde_json::json;

/// Text of 20 KB that says what it is.
fn long(what: &str) -> String {
    format!("{what}: {}", "one more line\n".repeat(1500))
}

fn call(worker: &str, id: &str, tool: &str, input: Value) -> NewExec {
    NewExec {
        id: Some(id.into()),
        worker_id: worker.into(),
        tool: tool.into(),
        input,
        cwd: None,
        timeout_secs: 60,
        requested_by: "a-1".into(),
    }
}

/// The type and the length of a call's stored input and output.
async fn stored(s: &Store, id: &'static str) -> (String, i64, String, i64) {
    let sql =
        "SELECT typeof(input), length(input), typeof(output), coalesce(length(output), 0) FROM execs WHERE id = ?1";
    s.db.read(move |c| {
        c.query_row(sql, [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).ctx("read how a call is stored")
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn a_long_command_and_its_long_output_are_kept_packed() {
    let (_d, s) = store().await;
    let w = enrolled(&s, "a").await;
    let input = json!({ "command": long("echo") });
    let output = ToolOutput::ok(long("printed")).with_metadata(json!({ "exit_code": 0 }));
    assert!(s.create_exec(call(&w, "a-1.1.1.0", "shell", input.clone())).await.unwrap().1);
    assert!(s.finish_exec("a-1.1.1.0", &output, 1).await.unwrap());

    let (input_is, input_len, output_is, output_len) = stored(&s, "a-1.1.1.0").await;
    assert_eq!((input_is.as_str(), output_is.as_str()), ("blob", "blob"));
    assert!(input_len < 2000 && output_len < 2000, "{input_len} and {output_len} bytes");

    let row = s.exec("a-1.1.1.0").await.unwrap().unwrap();
    assert_eq!((&row.input, row.output.as_ref()), (&input, Some(&output)));
    let calls = s.session_calls("a-1", 1, &["shell"]).await.unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!((&calls[0].input, &calls[0].metadata), (&input, &output.metadata));

    // The same id again is the same call only with the same command.
    assert!(!s.create_exec(call(&w, "a-1.1.1.0", "shell", input)).await.unwrap().1);
    let other = call(&w, "a-1.1.1.0", "shell", json!({ "command": long("other") }));
    assert!(matches!(s.create_exec(other).await, Err(StoreError::Refused(_))));
    assert!(!s.finish_exec("a-1.1.1.0", &ToolOutput::ok(long("late")), 1).await.unwrap(), "it has its result");
    assert!(!s.finish_exec("unknown", &output, 1).await.unwrap(), "there is no such call");
}

#[tokio::test]
async fn what_queries_look_into_and_what_is_short_stays_plain() {
    let (_d, s) = store().await;
    let w = enrolled(&s, "a").await;
    let seen = ToolOutput::ok(long("seen")).with_metadata(json!({ "looked": true }));
    for (id, tool, input, output) in [
        ("look", "look", json!({ "pages": [long("/")] }), seen),
        ("read", "read", json!({ "path": long("p") }), ToolOutput::ok("short")),
        ("short", "shell", json!({ "command": "true" }), ToolOutput::ok("short")),
    ] {
        s.create_exec(call(&w, id, tool, input.clone())).await.unwrap();
        s.finish_exec(id, &output, 1).await.unwrap();
        let (input_is, _, output_is, _) = stored(&s, id).await;
        assert_eq!((input_is.as_str(), output_is.as_str()), ("text", "text"), "{id}");
        let row = s.exec(id).await.unwrap().unwrap();
        assert_eq!((row.input, row.output), (input, Some(output)), "{id}");
    }
}

#[tokio::test]
async fn a_damaged_packed_row_is_an_error() {
    let (_d, s) = store().await;
    let w = enrolled(&s, "a").await;
    let whole = pack(&json!({ "command": long("echo") }).to_string()).unwrap();
    let cut = whole[..whole.len() / 2].to_vec();
    for (id, blob) in [("garbage", vec![0xFF, 0xFE, 0xFD]), ("cut", cut), ("empty", Vec::new())] {
        s.create_exec(call(&w, id, "shell", json!({}))).await.unwrap();
        let sql = "UPDATE execs SET input = ?2 WHERE id = ?1";
        s.db.write(move |c| c.execute(sql, params![id, blob]).ctx("damage a row")).await.unwrap();
        assert!(s.exec(id).await.is_err(), "{id}");
    }
}
