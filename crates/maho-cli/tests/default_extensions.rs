use maho_ext_api::Extension;

#[test]
fn default_extensions_test_binary_links() {
    // The single-profile build ships no SUL task isolation config helper.
    let _ = std::any::type_name::<dyn Extension>();
}
