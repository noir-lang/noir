// The `fold` example from the arrays chapter of the language reference.
fn main() {
    let a1 = [1];
    let a2 = [1, 2];
    let a3 = [1, 2, 3];

    let f = |a, b| a - b;
    assert_eq(a1.fold(10, f), 9);
    assert_eq(a2.fold(10, f), 7);
    assert_eq(a3.fold(10, f), 4);
}
