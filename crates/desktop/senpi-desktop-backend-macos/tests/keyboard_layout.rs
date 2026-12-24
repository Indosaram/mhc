//! The layout read needs the real main thread, which the test harness keeps for itself.

const NAME: &str = "a_layout_read_on_the_main_thread_opens_it_to_the_other_threads";

fn main() {
    let given = |name: &str| std::env::args_os().any(|argument| argument == name);
    if given("--list") {
        if !given("--ignored") {
            println!("{NAME}: test");
        }
    } else {
        #[cfg(target_os = "macos")]
        {
            use senpi_desktop_backend_macos::read_keyboard_layout;
            read_keyboard_layout().expect("layout on the main thread");
            std::thread::spawn(read_keyboard_layout)
                .join()
                .expect("reading thread")
                .expect("layout on another thread");
        }
    }
}
