//! Checks that tests interpreted at comptime (`--force-comptime`, `--coverage`) make the same
//! oracle calls, with the same inputs, as the same tests compiled and executed, by running them
//! against an oracle resolver which records every call it receives.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

use assert_cmd::prelude::*;
use assert_fs::TempDir;
use assert_fs::prelude::{FileWriteStr, PathChild};
use serde_json::{Value, json};

/// Each `echo_*` oracle takes a value and returns it, which the resolver does by answering with
/// the call's inputs: the layout of an argument and of a return value of the same type are the
/// same. A layout the interpreter gets wrong on either side then shows up as a failed assertion
/// in the comptime run, and the recorded inputs show any difference on the way in. Any other
/// oracle returns unit, and is answered with no values.
const SOURCE: &str = r#"
#[derive(Eq)]
pub struct Inner { a: u8, b: [i16; 2] }
#[derive(Eq)]
pub struct Outer { x: Field, inner: Inner, flag: bool }
#[derive(Eq)]
pub struct Storage { items: [u32; 3], len: u32 }
// Vectors returned from oracles cannot hold arrays.
#[derive(Eq)]
pub struct Pair { a: u8, b: i16 }

#[oracle(echo_field)]
unconstrained fn echo_field(x: Field) -> Field {}
#[oracle(echo_bool)]
unconstrained fn echo_bool(x: bool) -> bool {}
#[oracle(echo_u8)]
unconstrained fn echo_u8(x: u8) -> u8 {}
#[oracle(echo_i8)]
unconstrained fn echo_i8(x: i8) -> i8 {}
#[oracle(echo_i64)]
unconstrained fn echo_i64(x: i64) -> i64 {}
#[oracle(echo_u128)]
unconstrained fn echo_u128(x: u128) -> u128 {}
#[oracle(echo_str)]
unconstrained fn echo_str(x: str<5>) -> str<5> {}
#[oracle(echo_array)]
unconstrained fn echo_array(x: [Field; 3]) -> [Field; 3] {}
#[oracle(echo_nested_array)]
unconstrained fn echo_nested_array(x: [[u8; 2]; 2]) -> [[u8; 2]; 2] {}
#[oracle(echo_struct)]
unconstrained fn echo_struct(x: Outer) -> Outer {}
#[oracle(echo_struct_array)]
unconstrained fn echo_struct_array(x: [Inner; 2]) -> [Inner; 2] {}
#[oracle(echo_storage)]
unconstrained fn echo_storage(x: Storage) -> Storage {}
#[oracle(echo_tuple)]
unconstrained fn echo_tuple(x: (Field, (u8, bool), [u16; 2])) -> (Field, (u8, bool), [u16; 2]) {}
#[oracle(echo_vector)]
unconstrained fn echo_vector(x: [u32]) -> [u32] {}
#[oracle(echo_struct_vector)]
unconstrained fn echo_struct_vector(x: [Pair]) -> [Pair] {}
#[oracle(echo_mixed)]
unconstrained fn echo_mixed(x: (u64, [Field], Inner)) -> (u64, [Field], Inner) {}
#[oracle(notify)]
unconstrained fn notify(x: Field, y: [u8; 2]) {}

#[test]
unconstrained fn oracle_values_round_trip() {
    assert_eq(echo_field(-1), -1);
    assert_eq(echo_bool(true), true);
    assert_eq(echo_u8(255), 255);
    assert_eq(echo_i8(-128), -128);
    assert_eq(echo_i64(-9_000_000_000), -9_000_000_000);
    assert_eq(echo_u128(340282366920938463463374607431768211455), 340282366920938463463374607431768211455);
    assert_eq(echo_str("hello"), "hello");
    assert_eq(echo_array([1, 2, 3]), [1, 2, 3]);
    assert_eq(echo_nested_array([[1, 2], [3, 4]]), [[1, 2], [3, 4]]);

    let outer = Outer { x: 7, inner: Inner { a: 8, b: [-9, 10] }, flag: true };
    assert_eq(echo_struct(outer), outer);

    let inners = [Inner { a: 1, b: [-2, 3] }, Inner { a: 4, b: [5, -6] }];
    assert_eq(echo_struct_array(inners), inners);

    let storage = Storage { items: [11, 12, 0], len: 2 };
    assert_eq(echo_storage(storage), storage);

    let tuple = (13, (14, false), [15, 16]);
    assert_eq(echo_tuple(tuple), tuple);

    let vector = @[17, 18, 19];
    assert_eq(echo_vector(vector), vector);
    let empty: [u32] = @[];
    assert_eq(echo_vector(empty).len(), 0);

    let pairs = @[Pair { a: 20, b: -21 }, Pair { a: 22, b: 23 }];
    assert_eq(echo_struct_vector(pairs), pairs);

    let mixed = (26, @[27, 28], Inner { a: 29, b: [30, -31] });
    assert_eq(echo_mixed(mixed), mixed);

    notify(32, [33, 34]);
}
"#;

/// The `(function, inputs)` of every `resolve_foreign_call` request, in the order received.
type Calls = Arc<Mutex<Vec<(String, Value)>>>;

/// Starts a JSON-RPC oracle resolver on a free local port which records every call, answering an
/// `echo_*` oracle with its own inputs and any other with no values. Returns its URL and the recorded calls.
fn start_echo_resolver() -> (String, Calls) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let calls: Calls = Arc::default();
    let recorded = calls.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let recorded = recorded.clone();
            thread::spawn(move || serve_connection(stream, &recorded));
        }
    });
    (url, calls)
}

/// Answers the HTTP requests on one keep-alive connection until the client closes it.
fn serve_connection(stream: TcpStream, calls: &Calls) {
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    loop {
        let mut content_length = None;
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let header = line.trim_end();
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                content_length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; content_length.expect("request without content-length")];
        reader.read_exact(&mut body).unwrap();

        let request: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(request["method"], "resolve_foreign_call", "{request}");
        let call = &request["params"][0];
        let function = call["function"].as_str().unwrap().to_string();
        let inputs = call["inputs"].clone();
        let values = if function.starts_with("echo_") { inputs.clone() } else { json!([]) };
        calls.lock().unwrap().push((function, inputs));

        let response =
            json!({ "jsonrpc": "2.0", "id": request["id"], "result": { "values": values } })
                .to_string();
        write!(
            writer,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{response}",
            response.len()
        )
        .unwrap();
        writer.flush().unwrap();
    }
}

/// Runs `nargo test` on the project with `flags` against a fresh echo resolver, asserting that
/// the test passes, and returns the oracle calls the resolver received.
fn run_against_echo_resolver(
    project_dir: &std::path::Path,
    flags: &[&str],
) -> Vec<(String, Value)> {
    let (url, calls) = start_echo_resolver();
    let mut cmd = Command::cargo_bin("nargo").unwrap();
    cmd.current_dir(project_dir).args(["test", "--oracle-resolver", &url]).args(flags);
    cmd.assert().success();
    calls.lock().unwrap().clone()
}

#[test]
fn interpreted_tests_make_the_same_oracle_calls_as_executed_tests() {
    let test_dir = TempDir::new().unwrap();
    let mut cmd = Command::cargo_bin("nargo").unwrap();
    cmd.current_dir(&test_dir).arg("new").arg("--lib").arg("oracles");
    cmd.assert().success();
    let project_dir = test_dir.child("oracles");
    project_dir.child("src").child("lib.nr").write_str(SOURCE).unwrap();

    let executed = run_against_echo_resolver(project_dir.path(), &[]);
    let functions: Vec<&str> = executed.iter().map(|(function, _)| function.as_str()).collect();
    assert!(
        functions.contains(&"echo_mixed") && functions.contains(&"notify"),
        "the executed run should reach every oracle, got {functions:?}"
    );

    let comptime = run_against_echo_resolver(project_dir.path(), &["--force-comptime"]);
    assert_eq!(comptime, executed, "--force-comptime made different oracle calls");

    let coverage = run_against_echo_resolver(project_dir.path(), &["--coverage"]);
    assert_eq!(coverage, executed, "--coverage made different oracle calls");
}
