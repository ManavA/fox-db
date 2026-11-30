pub mod left {
    pub trait Speak {
        fn speak(&self);
    }
}
pub mod right {
    pub trait Speak {
        fn speak(&self);
    }
}
pub struct First;
pub struct Second;
pub struct Third;
impl crate::left::Speak for First {
    fn speak(&self) {}
}
impl crate::right::Speak for Second {
    fn speak(&self) {}
}
use crate::left::Speak as Alias;
impl Alias for Third {
    fn speak(&self) {}
}
impl First {
    pub fn speak(&self) {}
}

mod external;
