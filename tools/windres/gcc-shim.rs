// gcc 最小 shim：仅实现 windres 所需的 `gcc -E ... input.rc`（可选 -o out）预处理。
// 我们的 .rc 不含任何 #include/#define，预处理等价于原样拷贝。
// 用法由 windres 内部调用，不接受交互参数。
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut input: Option<String> = None;
    let mut output: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "-o" {
            output = args.get(i + 1).cloned();
            i += 2;
            continue;
        }
        if a.starts_with('-') {
            // 忽略所有选项（-E -xc-header -D... 等）；带空格值的选项不在 windres 调用中
            i += 1;
            continue;
        }
        input = Some(a.clone());
        i += 1;
    }
    let input = match input {
        Some(p) => p,
        None => std::process::exit(2),
    };
    let data = fs::read(Path::new(&input)).expect("read input rc");
    match output {
        Some(p) => fs::write(p, &data).expect("write -o"),
        None => io::stdout().write_all(&data).expect("write stdout"),
    }
}
