pub mod cvode;
pub mod ida;

trait SundialsStatusExt {
    fn as_sundials_status(&self) -> i32;
}

impl<T, E> SundialsStatusExt for Result<T, E> {
    fn as_sundials_status(&self) -> i32 {
        match self {
            Ok(_) => 0,
            Err(_) => -1,
        }
    }
}
