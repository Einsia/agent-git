use std::io::{self, BufRead, Write};

fn main() {
    if std::env::args().nth(1).as_deref() != Some("app-server") {
        return;
    }
    let mut output = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let line = line.unwrap();
        let response = if line.contains("\"method\":\"initialize\"") {
            r#"{"id":1,"result":{}}"#
        } else if line.contains("\"method\":\"config/read\"") {
            r#"{"id":2,"result":{"config":{"model_provider":null,"model_providers":{}}}}"#
        } else if line.contains("\"method\":\"thread/read\"") {
            r#"{"id":3,"error":{"code":-32600,"message":"fixture has no indexed thread"}}"#
        } else {
            continue;
        };
        writeln!(output, "{response}").unwrap();
        output.flush().unwrap();
    }
}
