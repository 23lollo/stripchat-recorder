use chrono::Local;

pub fn line(message: &str) {
    println!("[{}] {message}", Local::now().format("%H:%M:%S"));
}

pub fn warn(message: &str) {
    line(&format!("warning: {message}"));
}
