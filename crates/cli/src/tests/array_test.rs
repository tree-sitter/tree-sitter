use crate::tests::helpers::{c_tests::CTest, fixtures::root_dir};

#[test]
fn test_lib_array_aliasing() {
    CTest::new("array_test.c")
        .include(root_dir().join("lib/src"))
        .run();
}

#[test]
fn test_generated_array_template_aliasing() {
    CTest::new("array_test.c")
        .include(root_dir().join("crates/generate/src/templates"))
        .run();
}
