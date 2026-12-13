mod fallback {
    pub fn removed() -> u8 {
        2
    }
    pub fn conditional() -> u8 {
        2
    }
}
use self::fallback::*;

fn removed() -> u8 {
    #![cfg(any())]
    1
}
fn enabled() -> u8 {
    #![cfg(not(any()))]
    1
}
fn conditional() -> u8 {
    #![cfg(debug_assertions)]
    1
}
fn alternative() -> u8 {
    #![cfg_attr(all(), cfg(any()))]
    1
}
fn alternative() -> u8 {
    2
}

pub fn selections() -> [u8; 5] {
    [
        fallback::conditional(),
        removed(),
        enabled(),
        conditional(),
        alternative(),
    ]
}
