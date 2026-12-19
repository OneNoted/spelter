pub fn keyed(name: &str) -> spelter::Stack {
    spelter::Stack::new(name).state_key(spelter::Secret::new([7; 32]))
}
