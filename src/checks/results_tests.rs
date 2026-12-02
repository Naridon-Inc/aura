use super::*;

fn id(rel: &str, name: &str, container: Option<&str>) -> TestId {
    TestId { rel: rel.into(), name: name.into(), container: container.map(String::from) }
}

const CARGO_FAIL: &str = "   Compiling fixture v0.1.0 (/x/rs)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 1.21s
     Running unittests src/lib.rs (target/debug/deps/fixture-6b5074602f5d8170)

running 2 tests
test auth::tests::login_ok ... ok
test auth::tests::login_bad_password ... FAILED

failures:

---- auth::tests::login_bad_password stdout ----

thread 'auth::tests::login_bad_password' (8284628) panicked at src/auth.rs:25:9:
assertion `left == right` failed
  left: 403
 right: 401
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


failures:
    auth::tests::login_bad_password

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.00s

error: test failed, to rerun pass `--lib`
     Running tests/api.rs (target/debug/deps/api-90228febcb75b3ab)

running 2 tests
test handle_denies ... FAILED
test handle_denies_twice ... ok

failures:

---- handle_denies stdout ----

thread 'handle_denies' (8285314) panicked at tests/api.rs:10:5:
called `Option::unwrap()` on a `None` value
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


failures:
    handle_denies

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.00s
";

#[test]
fn libtest_lines_and_panic_messages() {
    let tests = [
        id("src/auth.rs", "login_ok", Some("tests")),
        id("src/auth.rs", "login_bad_password", Some("tests")),
        id("tests/api.rs", "handle_denies", None),
    ];
    let p = parse(Runner::Cargo, CARGO_FAIL, &tests);
    assert_eq!(p.outcomes.len(), 3, "the filter's extra match is left out");
    assert_eq!(p.outcomes[&tests[0]], Outcome { verdict: Verdict::Passed, detail: None });
    assert_eq!(p.outcomes[&tests[1]].detail.as_deref(), Some("left: 403, right: 401"));
    assert_eq!(p.outcomes[&tests[2]].detail.as_deref(), Some("called `Option::unwrap()` on a `None` value"));
    assert!(p.build_error.is_none());
}

#[test]
fn a_cargo_build_failure_names_its_first_error() {
    let out = "   Compiling fixture v0.1.0 (/x)
error[E0061]: this function takes 3 arguments but 2 arguments were supplied
 --> src/api.rs:4:11
  |
4 |     match login(user, pass) {
error: could not compile `fixture` (lib) due to 1 previous error
";
    let p = parse(Runner::Cargo, out, &[id("src/auth.rs", "login_ok", None)]);
    assert!(p.outcomes.is_empty());
    assert_eq!(
        p.build_error.as_deref(),
        Some("error[E0061]: this function takes 3 arguments but 2 arguments were supplied (src/api.rs:4:11)")
    );
}

const PYTEST_FAIL: &str = ".F.                                                                      [100%]
=================================== FAILURES ===================================
____________________________ TestBad.test_login_bad ____________________________

self = <test_auth.TestBad object at 0x105333590>

    def test_login_bad(self):
>       assert login(\"ana\", \"nope\") == 401
E       AssertionError: assert 403 == 401
E        +  where 403 = login('ana', 'nope')

tests/test_auth.py:10: AssertionError
==================================== PASSES ====================================
=========================== short test summary info ============================
PASSED tests/test_auth.py::test_login_ok
PASSED tests/test_api.py::test_handle
FAILED tests/test_auth.py::TestBad::test_login_bad - AssertionError: assert 4...
1 failed, 2 passed in 0.04s
";

#[test]
fn pytest_summary_with_the_full_assertion() {
    let tests = [
        id("tests/test_auth.py", "test_login_ok", None),
        id("tests/test_auth.py", "test_login_bad", Some("TestBad")),
        id("tests/test_api.py", "test_handle", None),
    ];
    let p = parse(Runner::Pytest, PYTEST_FAIL, &tests);
    assert_eq!(p.outcomes.len(), 3);
    assert_eq!(p.outcomes[&tests[1]].verdict, Verdict::Failed);
    assert_eq!(p.outcomes[&tests[1]].detail.as_deref(), Some("AssertionError: assert 403 == 401"));
    assert_eq!(p.outcomes[&tests[2]].verdict, Verdict::Passed);
}

#[test]
fn pytest_that_cannot_import_reports_why() {
    let out = "E   ModuleNotFoundError: No module named 'app'\n1 error in 0.02s\n";
    let p = parse(Runner::Pytest, out, &[id("tests/test_a.py", "test_x", None)]);
    assert_eq!(p.build_error.as_deref(), Some("ModuleNotFoundError: No module named 'app'"));
}

const BUN_FAIL: &str = "bun test v1.2.5 (013fdddc)

src/auth.test.ts:
\u{1b}[32m(pass)\u{1b}[0m auth > login ok [0.41ms]
8 |   test(\"login bad\", () => {
9 |     expect(login(\"ana\", \"nope\")).toBe(401);
                                     ^
error: expect(received).toBe(expected)

Expected: 401
Received: 403

      at <anonymous> (/x/src/auth.test.ts:9:34)
(fail) auth > login bad [1.55ms]

src/api.test.ts:
(pass) handle welcomes [0.03ms]

 2 pass
 1 fail
";

#[test]
fn bun_pass_fail_lines_and_expectations() {
    let tests = [
        id("src/auth.test.ts", "login ok", Some("auth")),
        id("src/auth.test.ts", "login bad", Some("auth")),
        id("src/api.test.ts", "handle welcomes", None),
    ];
    let p = parse(Runner::Bun, BUN_FAIL, &tests);
    assert_eq!(p.outcomes.len(), 3);
    assert_eq!(p.outcomes[&tests[1]].detail.as_deref(), Some("expected 401, got 403"));
    assert_eq!(p.outcomes[&tests[0]].verdict, Verdict::Passed);
}

#[test]
fn jest_and_vitest_json_reports() {
    let out = r#"some banner
{"numFailedTests":1,"testResults":[{"name":"/x/a.test.ts","message":"","assertionResults":[
 {"title":"adds","fullName":"math adds","status":"passed","failureMessages":[]},
 {"title":"subtracts","fullName":"math subtracts","status":"failed","failureMessages":["Error: expect(received).toBe(expected)\n\nExpected: 1"]}
]}]}
"#;
    let tests = [id("a.test.ts", "adds", Some("math")), id("a.test.ts", "subtracts", Some("math"))];
    let p = parse(Runner::Vitest, out, &tests);
    assert_eq!(p.outcomes[&tests[0]].verdict, Verdict::Passed);
    assert_eq!(p.outcomes[&tests[1]].detail.as_deref(), Some("Error: expect(received).toBe(expected)"));
}

#[test]
fn long_details_are_cut() {
    let s = short(&"x".repeat(400));
    assert_eq!(s.chars().count(), MAX_DETAIL);
    assert!(s.ends_with('…'));
}
