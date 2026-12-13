mod api {
    #![path = "alternate"]
    pub mod child;
}

pub fn selected() -> u8 {
    self::api::child::pick()
}
