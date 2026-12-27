// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

fn say(role: &str, text: &str) -> Value {
    json!({"type": "message", "id": format!("msg_{role}"), "role": role,
           "content": [{"type": "input_text", "text": text}]})
}

fn function(name: &str) -> Value {
    json!({"type": "function", "name": name, "description": format!("The tool {name}."),
           "strict": false, "parameters": {"type": "object", "properties": {}}})
}

/// As Codex 0.180 sends it: `core/src/client.rs` for the order of the items,
/// `tools/src/tool_spec.rs` for the tools.
fn codex(more: &[Value]) -> Value {
    let mut input = vec![
        say("developer", "You are an agent."),
        say("developer", "<permissions>A sandbox.</permissions>"),
        say("user", "<environment_context>/work</environment_context>"),
        say("user", "Do it."),
    ];
    input.extend_from_slice(more);
    json!({
        "model": "org/model", "stream": true, "input": input,
        "tools": [
            function("exec_command"),
            {"type": "namespace", "name": "mcp__termos", "description": "TermOS's windows.",
             "tools": [function("list_panes"), function("read_pane")]},
            {"type": "web_search", "external_web_access": true},
        ],
        "tool_choice": "auto", "parallel_tool_calls": true,
        "reasoning": {"effort": null, "summary": "auto"}, "store": false,
        "include": ["reasoning.encrypted_content"], "prompt_cache_key": "k",
        "client_metadata": {"x-codex-turn-metadata": "{\"thread_source\":\"user\"}"},
    })
}

fn asked(body: Value) -> Asked {
    request(body).expect("a request")
}

fn roles(body: &Value) -> Vec<&str> {
    let items = body["input"].as_array().expect("items").iter();
    items
        .map(|i| match text_at(i, "role") {
            "" => text_at(i, "type"),
            role => role,
        })
        .collect()
}

fn tool_names(body: &Value) -> Vec<&str> {
    let tools = body["tools"].as_array().expect("tools").iter();
    tools.map(|t| text_at(t, "name")).collect()
}

#[test]
fn the_first_texts_become_one_system_text() {
    let mut body = codex(&[]);
    body["instructions"] = json!("Before all.");
    let a = asked(body);
    assert_eq!(
        a.body["instructions"],
        "Before all.\n\nYou are an agent.\n\n<permissions>A sandbox.</permissions>\n\n\
         Tools whose names begin with mcp__termos__: TermOS's windows."
    );
    assert_eq!(roles(&a.body), ["user"]);
    // What says nothing to llama-server goes through, but for a `null` that
    // it would stumble over.
    assert_eq!(a.body["reasoning"], json!({"summary": "auto"}));
    assert_eq!(a.body["prompt_cache_key"], "k");
    assert_eq!(a.body["stream"], true);
}

#[test]
fn a_later_note_is_not_the_users_word() {
    let answer = json!({"type": "message", "role": "assistant",
                        "content": [{"type": "output_text", "text": "Done."}]});
    let later = say("developer", "The network is open now.");
    let a = asked(codex(&[answer, later, say("user", "Again.")]));
    assert_eq!(roles(&a.body), ["user", "assistant", "user"]);
    let said = &a.body["input"][2]["content"];
    assert_eq!(
        said[0]["text"],
        "[A note from the program you run in, not from the user:]\nThe network is open now.\n\
         [End of the note.]"
    );
    assert_eq!(said[1]["text"], "Again.");
    assert_eq!(said.as_array().map(Vec::len), Some(2));
}

#[test]
fn users_in_a_row_become_one() {
    let a = asked(codex(&[json!({"role": "user", "content": "Please."})]));
    assert_eq!(roles(&a.body), ["user"]);
    let parts = a.body["input"][0]["content"].as_array().expect("parts");
    let texts: Vec<&str> = parts.iter().map(|p| text_at(p, "text")).collect();
    assert_eq!(
        texts,
        [
            "<environment_context>/work</environment_context>",
            "Do it.",
            "Please."
        ]
    );
}

/// The router does nothing else meanwhile.
#[test]
fn many_of_a_kind_do_not_take_minutes() {
    let since = std::time::Instant::now();
    let many = 30_000;
    let input: Vec<Value> = (0..many)
        .map(|n| json!({"role": "user", "content": n.to_string()}))
        .collect();
    let tools: Vec<Value> = (0..many).map(|_| function("a")).collect();
    let a = asked(json!({"input": input, "tools": tools}));
    let said = a.body["input"][0]["content"].as_array();
    assert_eq!(said.map(Vec::len), Some(many));
    assert_eq!(
        a.body["tools"][many - 1]["name"],
        format!("a_{many}").as_str()
    );
    assert!(since.elapsed() < std::time::Duration::from_secs(30));
}

fn call(space: Option<&str>, name: &str) -> Value {
    let mut c = json!({"type": "function_call", "call_id": "call_1", "name": name,
                       "arguments": "{\"pane\":1}"});
    if let Some(space) = space {
        c["namespace"] = json!(space);
    }
    c
}

#[test]
fn a_namespace_goes_flat_and_comes_back() {
    let a = asked(codex(&[]));
    assert_eq!(
        tool_names(&a.body),
        [
            "exec_command",
            "mcp__termos__list_panes",
            "mcp__termos__read_pane"
        ]
    );
    assert_eq!(a.notes, ["tool \"web_search\""]);
    let odd = asked(json!({"tools": ["x", {"type": "namespace", "name": "n", "tools": [5]}]}));
    assert_eq!((odd.body, odd.notes.len()), (json!({}), 2));
    let answer = json!({"id": "resp_1", "output": [
        call(None, "mcp__termos__read_pane"), call(None, "exec_command"), call(None, "made_up"),
    ]});
    let back = whole(answer, &a.names);
    assert_eq!(back["output"][0], call(Some("mcp__termos"), "read_pane"));
    assert_eq!(back["output"][1], call(None, "exec_command"));
    // Codex says that there is no such tool.
    assert_eq!(back["output"][2], call(None, "made_up"));
}

#[test]
fn equal_names_stay_apart() {
    let mut body = codex(&[call(Some("mcp__termos"), "read_pane")]);
    body["tools"] = json!([
        function("mcp__termos__read_pane"),
        {"type": "namespace", "name": "mcp__termos", "description": "", "tools": [function("read_pane")]},
        {"type": "namespace", "name": "functions", "description": "Its own.", "tools": [function("shell")]},
    ]);
    let a = asked(body);
    assert_eq!(
        tool_names(&a.body),
        [
            "mcp__termos__read_pane",
            "mcp__termos__read_pane_2",
            "shell"
        ]
    );
    let mut second = call(None, "mcp__termos__read_pane_2");
    a.names.give_back(&mut second);
    assert_eq!(second, call(Some("mcp__termos"), "read_pane"));
    let mut plain = call(None, "mcp__termos__read_pane");
    a.names.give_back(&mut plain);
    assert_eq!(plain, call(None, "mcp__termos__read_pane"));
    // The earlier call was of the second one.
    assert_eq!(a.body["input"][1]["name"], "mcp__termos__read_pane_2");
    // Neither line would say anything.
    let first = text_at(&a.body, "instructions");
    assert!(!first.contains("begin with"), "{first}");
}

#[test]
fn earlier_calls_get_the_same_names() {
    let output = json!({"type": "function_call_output", "call_id": "call_1", "output": "ok"});
    let odd = json!({"type": "function_call_output", "call_id": "call_1", "output": "ok",
                     "role": "developer", "content": []});
    let a = asked(codex(&[
        json!({"type": "reasoning", "summary": [], "encrypted_content": "",
               "content": [{"type": "reasoning_text", "text": "First"},
                           {"type": "reasoning_text", "text": "then"}]}),
        call(Some("mcp__termos"), "read_pane"),
        output.clone(),
        // Of a server that is gone.
        call(Some("mcp__old"), "find"),
        odd,
        json!({"type": "reasoning", "summary": [], "encrypted_content": "x"}),
        json!({"type": "web_search_call", "status": "completed"}),
    ]));
    assert_eq!(
        roles(&a.body),
        [
            "user",
            "reasoning",
            "function_call",
            "function_call_output",
            "function_call",
            "function_call_output"
        ]
    );
    let input = &a.body["input"];
    assert_eq!(
        input[1]["content"],
        json!([{"type": "reasoning_text", "text": "First\nthen"}])
    );
    assert_eq!(input[2], call(None, "mcp__termos__read_pane"));
    assert_eq!(input[4]["name"], "mcp__old__find");
    assert_eq!(
        a.notes[1..],
        [
            "item \"reasoning\" without a text",
            "item \"web_search_call\""
        ]
    );
}

/// llama-server reads the arguments of earlier calls for most templates, and
/// refuses the conversation when it cannot.
#[test]
fn a_broken_call_does_not_block_the_conversation() {
    for (said, sent) in [
        ("{\"cmd\": \"ls\"}", "{\"cmd\": \"ls\"}"),
        ("{\"cmd\": \"ls", r#"{"not_json":"{\"cmd\": \"ls"}"#),
        ("[1]", r#"{"not_json":"[1]"}"#),
        ("", "{}"),
    ] {
        let mut c = call(None, "exec_command");
        c["arguments"] = json!(said);
        let a = asked(codex(&[c]));
        assert_eq!(a.body["input"][1]["arguments"], sent, "{said}");
    }
}

/// Codex puts text that nobody typed (a plan the user agreed to, what another
/// program added) into the conversation as the output of a tool that was never
/// called. llama-server refuses the whole conversation for one, from then on.
#[test]
fn an_output_without_a_call_is_a_note() {
    let plan = json!({"type": "function_call_output", "namespace": "agent",
                      "name": "proposed_plan", "output": "1. Look.\n2. Mend."});
    let parts = json!({"type": "function_call_output", "call_id": null,
                       "output": [{"type": "input_text", "text": "More."}]});
    let a = asked(codex(&[plan, parts, say("user", "Implement the plan.")]));
    assert_eq!(roles(&a.body), ["user"]);
    let said = a.body["input"][0]["content"].as_array().expect("parts");
    let texts: Vec<&str> = said.iter().map(|p| text_at(p, "text")).collect();
    assert_eq!(
        texts[2..],
        [
            "[A note from the program you run in, not from the user (proposed_plan):]\n1. Look.\n\
             2. Mend.\n[End of the note.]",
            "[A note from the program you run in, not from the user:]\nMore.\n[End of the note.]",
            "Implement the plan.",
        ]
    );
}

#[test]
fn an_unknown_item_is_named_and_refused() {
    let e = request(codex(&[
        json!({"type": "custom_tool_call", "name": "x", "input": ""}),
    ]))
    .expect_err("refused");
    assert_eq!(e.code, "invalid_prompt");
    assert_eq!(
        e.message,
        "TermOS's local models do not know \"custom_tool_call\", which this client sent. Update \
         TermOS, or start a new conversation."
    );
    assert_eq!(
        request(json!([1])).expect_err("refused").code,
        "invalid_prompt"
    );
}

#[test]
fn a_title_is_refused() {
    let mut body = codex(&[]);
    body["client_metadata"]["x-codex-turn-metadata"] =
        json!("{\"turn_id\":\"1\",\"thread_source\":\"thread_title\"}");
    let e = request(body).expect_err("refused");
    assert_eq!(e.code, "invalid_prompt");
    assert_eq!(
        e.message,
        "no titles from a local model: it answers one question at a time"
    );
}

#[test]
fn a_plain_request_and_its_answer_stay_as_they_are() {
    for body in [
        json!({"model": "m", "input": "hi"}),
        json!({"model": "m", "instructions": "Be kind.", "input": [
            {"role": "user", "content": "hi"},
            {"type": "message", "role": "assistant", "content": "hello", "id": "msg_1"},
            {"role": "user", "content": [{"type": "input_image", "image_url": "data:x"}]}],
            "tools": [function("a")], "tool_choice": {"type": "function", "name": "a"},
            "temperature": 0.5, "extra": [1]}),
        // Not for us to say what is wrong with it.
        json!({"model": "m", "input": 5, "tools": "x", "reasoning": {"effort": "low"}}),
    ] {
        let a = asked(body.clone());
        assert_eq!(a.body, body);
        assert_eq!((a.names, a.notes), (Names::default(), Vec::new()));
    }
    // Byte by byte, whatever TermOS makes of it.
    let odd = "event: response.created\ndata: {\"type\": \"response.created\", \"z\": 1.10, \
               \"a\": {}}\n\n";
    let mut e = Events::new(Names::default(), None);
    assert_eq!(e.feed(odd.as_bytes()), [odd]);
    // One event on several lines is still one.
    let mut e = Events::new(Names::default(), None);
    let lines = "data: {\"type\": \"response.new\",\ndata: \"a\": 1}\n\n";
    let got = e.feed(lines.as_bytes()).concat();
    assert_eq!(events(&got), [json!({"type": "response.new", "a": 1})]);
    // `[DONE]` belongs to the other API.
    assert_eq!(e.feed(b"data: [DONE]\n\n: comment\n\n"), [""; 0]);
}

/// An answer as llama.cpp b13171 streams it (`server-task.cpp`), with a call
/// of a tool.
fn stream(total: u64) -> String {
    let start = json!({"id": "resp_theirs", "object": "response", "status": "in_progress"});
    let thought = json!({"id": "rs_1", "summary": [], "type": "reasoning", "encrypted_content": "",
                         "content": [{"text": "Größe?", "type": "reasoning_text"}]});
    let done = json!({"id": "fc_1", "type": "function_call", "status": "completed",
                      "arguments": "{\"pane\":1}", "call_id": "call_1",
                      "name": "mcp__termos__read_pane"});
    let events = [
        json!({"type": "response.created", "response": start}),
        json!({"type": "response.in_progress", "response": start}),
        json!({"type": "response.output_item.added", "output_index": 0,
               "item": {"id": "rs_1", "type": "reasoning", "summary": [], "content": []}}),
        json!({"type": "response.reasoning_text.delta", "output_index": 0, "content_index": 0,
               "delta": "Größe?", "item_id": "rs_1"}),
        json!({"type": "response.output_item.added", "output_index": 1,
               "item": {"id": "fc_1", "type": "function_call", "arguments": "", "call_id": "call_1",
                        "name": "mcp__termos__read_pane", "status": "in_progress"}}),
        json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1",
               "output_index": 1, "delta": "{\"pane\":1}"}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": thought}),
        json!({"type": "response.output_item.done", "output_index": 1, "item": done}),
        json!({"type": "response.completed", "response": {
            "id": "resp_theirs", "object": "response", "status": "completed",
            "output": [thought, done], "usage": {"input_tokens": 90, "output_tokens": total - 90,
                "total_tokens": total, "input_tokens_details": {"cached_tokens": 0}}}}),
    ];
    let events = events.map(|e| format!("event: {}\r\ndata: {e}\r\n\r\n", text_at(&e, "type")));
    format!(":\n\n{}", events.concat())
}

/// The events in `text`, each with the name its data has, and on one line.
fn events(text: &str) -> Vec<Value> {
    let all = text.split_terminator("\n\n").map(|e| {
        let (name, data) = e.split_once("\ndata: ").unwrap_or_else(|| panic!("{e:?}"));
        assert!(!data.contains('\n'), "{e:?}");
        let v: Value = serde_json::from_str(data).unwrap_or_else(|x| panic!("{x}: {e:?}"));
        assert_eq!(name, format!("event: {}", text_at(&v, "type")));
        v
    });
    all.collect()
}

fn kinds(events: &[Value]) -> Vec<&str> {
    let short = |e| text_at(e, "type").trim_start_matches("response.");
    events.iter().map(short).collect()
}

fn read_through(mut e: Events, pieces: &[&[u8]]) -> String {
    let mut out = String::new();
    for p in pieces {
        out.push_str(&e.feed(p).concat());
    }
    out + &e.end().unwrap_or_default()
}

fn of_codex(context: Option<u64>) -> Events {
    Events::new(asked(codex(&[])).names, context)
}

#[test]
fn events_cut_anywhere_read_the_same() {
    let text = stream(100);
    let bytes = text.as_bytes();
    let all = read_through(of_codex(Some(32_768)), &[bytes]);
    let seen = events(&all);
    assert_eq!(
        kinds(&seen),
        [
            "created",
            "in_progress",
            "output_item.added",
            "reasoning_text.delta",
            "output_item.added",
            "function_call_arguments.delta",
            "output_item.done",
            "output_item.done",
            "completed"
        ]
    );
    for item in [
        &seen[4]["item"],
        &seen[7]["item"],
        &seen[8]["response"]["output"][1],
    ] {
        assert_eq!(item["name"], "read_pane", "{item}");
        assert_eq!(item["namespace"], "mcp__termos", "{item}");
    }
    for at in 0..bytes.len() {
        let (a, b) = bytes.split_at(at);
        assert_eq!(read_through(of_codex(Some(32_768)), &[a, b]), all, "{at}");
    }
    let each: Vec<&[u8]> = bytes.chunks(1).collect();
    assert_eq!(read_through(of_codex(Some(32_768)), &each), all);
}

/// llama.cpp calls an answer complete that stopped because there was no room
/// for more. Codex would run half a command, or keep half a summary in place
/// of the conversation.
#[test]
fn a_full_context_during_an_answer_is_said() {
    for (total, full) in [(997, false), (998, true), (1000, true)] {
        let seen = read_through(of_codex(Some(1000)), &[stream(total).as_bytes()]);
        let seen = events(&seen);
        let done = kinds(&seen).contains(&"output_item.done");
        let last = seen.last().expect("an event");
        assert_eq!(done, !full, "{total}: {last}");
        if full {
            assert_eq!(last["type"], "response.failed");
            assert_eq!(last["response"]["error"]["code"], "context_length_exceeded");
        } else {
            assert_eq!(last["type"], "response.completed");
        }
    }
    // Newer ones say so themselves, which Codex takes for the end of the turn.
    let newer = stream(1000).replace("response.completed", "response.incomplete");
    let seen = read_through(of_codex(Some(1000)), &[newer.as_bytes()]);
    assert!(seen.contains("context_length_exceeded"), "{seen}");
}

/// Codex leaves out the oldest message and asks for the whole summary again,
/// as often as there are messages. That makes room where there was none, but a
/// model that thought for thousands of tokens would do so each time.
#[test]
fn a_summary_that_fills_the_context_is_not_tried_for_hours() {
    let code = |kind: &str, context: u64| {
        let mut body = codex(&[]);
        body["client_metadata"]["x-codex-turn-metadata"] =
            json!(format!("{{\"request_kind\":\"{kind}\"}}"));
        // It read 90 tokens.
        let a = asked(body);
        let e = Events::new(a.names, Some(context)).of_a_summary(a.summary);
        let seen = events(&read_through(e, &[stream(context).as_bytes()]));
        let last = seen.last().expect("an event");
        let error = &last["response"]["error"];
        (
            text_at(error, "code").to_owned(),
            text_at(error, "message").to_owned(),
        )
    };
    let (end, why) = code("compaction", 1000);
    assert_eq!(end, "invalid_prompt");
    assert!(why.contains("Start a new conversation"), "{why}");
    // The conversation was too long.
    assert_eq!(code("compaction", 100).0, "context_length_exceeded");
    assert_eq!(code("turn", 1000).0, "context_length_exceeded");
}

#[test]
fn a_wait_begins_as_an_answer_does() {
    let mut e = of_codex(None);
    let mut all = e.waiting();
    all.push_str(&e.waiting());
    all.push_str(&e.feed(stream(100).as_bytes()).concat());
    assert!(e.ended());
    assert_eq!((e.end(), e.feed(b"data: {}\n\n")), (None, Vec::new()));
    let seen = events(&all);
    assert_eq!(
        kinds(&seen)[..5],
        [
            "created",
            "in_progress",
            "in_progress",
            "in_progress",
            "output_item.added"
        ]
    );
    // One answer, with one id.
    let id = text_at(&seen[0]["response"], "id");
    assert!(id.starts_with("resp_") && id != "resp_theirs", "{id}");
    for e in seen.iter().filter(|e| e.get("response").is_some()) {
        assert_eq!(e["response"]["id"], id, "{e}");
    }
    // Another one has another.
    assert!(!of_codex(None).waiting().contains(id));
    // In the middle of an answer its own id is said.
    let mut e = of_codex(None);
    e.feed(&stream(100).as_bytes()[..400]);
    let seen = events(&e.waiting());
    assert_eq!(kinds(&seen), ["in_progress"]);
    assert_eq!(seen[0]["response"]["id"], "resp_theirs");
}

#[test]
fn what_goes_wrong_has_a_code_codex_knows() {
    let too_long = br#"{"error":{"code":400,"message":"request (9 tokens) exceeds the available context size (8 tokens)","type":"exceed_context_size_error","n_ctx":8}}"#;
    assert_eq!(trouble(400, too_long).code, "context_length_exceeded");
    let wrong = br#"{"error":{"code":400,"message":"no","type":"invalid_request_error"}}"#;
    assert_eq!(trouble(400, wrong), Trouble::new("invalid_prompt", "no"));
    assert_eq!(trouble(404, b"File Not Found").code, "invalid_prompt");
    let t = trouble(
        500,
        br#"{"error":{"message":"a slip","type":"server_error"}}"#,
    );
    assert_eq!(t, Trouble::new("server_error", "a slip"));
    assert!(t.is_passing());
    assert_eq!(trouble(502, br#"{"error":"bad"}"#).message, "bad");
    assert_eq!(
        trouble(500, b" <html> ").message,
        "the model's server answered 500: <html>"
    );
    assert_eq!(
        Trouble::new(Trouble::FULL, "m").body(),
        json!({"error": {"code": "context_length_exceeded", "message": "m",
                         "type": "invalid_request_error"}})
    );

    // In the middle of an answer; llama-server gives it no name there.
    let mut e = of_codex(None);
    e.waiting();
    let bare = [b"data: ", &too_long[..], b"\n\n"].concat();
    let seen = events(&e.feed(&bare).concat());
    assert_eq!(kinds(&seen), ["failed"]);
    assert_eq!(
        seen[0]["response"]["error"]["code"],
        "context_length_exceeded"
    );
    assert!(e.ended());

    // It just ends: Codex asks again.
    let mut e = of_codex(None);
    let cut = stream(100);
    let cut = &cut.as_bytes()[..cut.find("response.completed").expect("the end")];
    let before = events(&e.feed(cut).concat());
    assert!(!kinds(&before).contains(&"output_item.done"));
    let seen = events(&e.end().expect("an event"));
    assert_eq!(kinds(&seen), ["failed"]);
    assert_eq!(seen[0]["response"]["error"]["code"], "server_error");
}

#[test]
fn a_line_without_an_end_ends_the_answer() {
    let mut e = of_codex(None);
    assert!(e.feed(b"data: \"").is_empty());
    let piece = vec![b'a'; LONGEST_LINE / 2];
    assert!(e.feed(&piece).is_empty());
    let seen = events(&e.feed(&piece).concat());
    assert_eq!(kinds(&seen), ["created", "failed"]);
    assert!(e.feed(b"\n\n").is_empty());
}
