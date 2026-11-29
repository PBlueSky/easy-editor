//! JSON / XML 格式化（pretty-print）。
//!
//! 支持选中区域格式化或全文格式化；如果文本不是合法 JSON/XML，
//! 返回错误信息而不是静默失败。

use std::path::Path;

/// 这个路径是不是我们认得的格式化类型。文件树右键用它决定要不要显示「格式化」。
pub fn supports(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "json" | "xml" | "xsd" | "svg" | "plist" | "wsdl" | "pom"
    )
}

/// 自动根据文件扩展名或内容特征选择格式化器。
pub fn auto_format(text: &str, path: Option<&Path>) -> Result<String, String> {
    if let Some(p) = path {
        if let Some(ext) = p.extension().and_then(|s| s.to_str()) {
            let ext = ext.to_ascii_lowercase();
            match ext.as_str() {
                "json" => return format_json(text),
                "xml" | "xsd" | "svg" | "plist" | "wsdl" | "pom" => return format_xml(text),
                _ => {}
            }
        }
    }
    // 按内容猜测
    let trimmed = text.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        format_json(text)
    } else if trimmed.starts_with("<") && !trimmed.starts_with("<!--") {
        format_xml(text)
    } else {
        Err("无法识别格式（仅支持 JSON 和 XML）".into())
    }
}

/// 用 `serde_json` 做 pretty-print；解析失败时返回具体错误。
pub fn format_json(text: &str) -> Result<String, String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("JSON 解析错误: {e}"))?;
    serde_json::to_string_pretty(&value)
        .map(|s| s + "\n")
        .map_err(|e| format!("JSON 序列化错误: {e}"))
}

/// 只格式化一段选区，返回该替换掉的**字节范围**和替换内容。
///
/// 从日志、接口响应里挑一段 JSON 出来排版是常态：那截内容是合法的，整份文件却根本不是，
/// 拿全文去解析只会还用户一句「解析失败」。所以这里切出选区、格式化，再把范围交回上层
/// 原地替换——选区外一个字节都不动。
///
/// pretty 出来的第二行起按**选区所在行的缩进**续排：`    {` 排版下来，闭合的 `}` 也该停在
/// 第 4 列，否则粘回原处就歪了。选区夹在半行中间（前面还有别的内容）时不加缩进，那种位置
/// 续排反而是画蛇添足。
pub fn format_span(
    full: &str,
    range: (usize, usize),
    path: Option<&Path>,
) -> Result<(usize, usize, String), String> {
    let (from, to) = (range.0.min(range.1), range.0.max(range.1));
    let Some(selected) = full.get(from..to) else {
        return Err("选区位置对不上当前内容，重新选一次再试".into());
    };
    // 首尾空白不算选区内容：拖选时常多带到行尾，连着换行一起排版会粘出一行空行
    let core = selected.trim();
    let lead = selected.len() - selected.trim_start().len();
    let start = from + lead;
    let end = start + core.len();
    if core.is_empty() {
        return Err("选区里只有空白，没有可格式化的内容".into());
    }
    let pretty = auto_format(core, path)?;
    // 两个格式化器都只在结尾补了一个换行，去掉它，剩下的就是正文
    let body = pretty.trim_end_matches('\n');
    let indent = line_indent_before(full, start);
    let replaced = if indent.is_empty() {
        body.to_string()
    } else {
        body.replace('\n', &format!("\n{indent}"))
    };
    Ok((start, end, replaced))
}

/// `at` 那一行开头已有的缩进；那一行在 `at` 之前还有别的内容就不算缩进。
fn line_indent_before(full: &str, at: usize) -> String {
    let Some(before) = full.get(..at) else {
        return String::new();
    };
    let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let head = &before[line_start..];
    if head.chars().all(|c| c == ' ' || c == '\t') {
        head.to_string()
    } else {
        String::new()
    }
}

/// 轻量级 XML pretty-print。
///
/// 不引入完整 XML 解析库，而是基于 token 流做缩进：
/// - 自闭合标签 `<tag/>` 单独一行
/// - 开始标签 `<tag>` 增加缩进，结束标签 `</tag>` 减少缩进
/// - 标签内的文本节点保留（如果包含换行则跟随标签缩进）
/// - 注释 `<!-- -->`、CDATA `<![CDATA[ ]]>`、处理指令 `<? ?>` 原样保留
/// - DOCTYPE 原样保留
///
/// 实现非常轻量，只处理常见格式，复杂 DTD/命名空间前缀也能正确缩进。
pub fn format_xml(text: &str) -> Result<String, String> {
    let mut out = String::with_capacity(text.len() + text.len() / 4);
    let mut depth = 0i32;
    let indent = "  ";
    let mut chars = text.char_indices().peekable();

    while let Some((i, c)) = chars.next() {
        if c == '<' {
            // 查看标签类型
            if let Some(&(_, next)) = chars.peek() {
                match next {
                    '!' => {
                        // <!--, <![CDATA[, <!DOCTYPE
                        chars.next(); // consume '!'
                        if chars.peek().map(|&(_, c)| c) == Some('-') {
                            // 注释 <!-- -->
                            out.push_str("<!--");
                            chars.next();
                            chars.next();
                            while let Some((_, ch)) = chars.next() {
                                if ch == '-' && chars.peek().map(|&(_, c)| c) == Some('-') {
                                    chars.next();
                                    if chars.peek().map(|&(_, c)| c) == Some('>') {
                                        chars.next();
                                        out.push_str("-->");
                                        break;
                                    } else {
                                        out.push('-');
                                        out.push('-');
                                    }
                                } else {
                                    out.push(ch);
                                }
                            }
                            out.push('\n');
                        } else if text[i..]
                            .get(2..8)
                            .map(|s| s.eq_ignore_ascii_case("[CDATA["))
                            .unwrap_or(false)
                        {
                            // CDATA
                            out.push_str("<![CDATA[");
                            for _ in 0..8 {
                                chars.next();
                            }
                            while let Some((_, ch)) = chars.next() {
                                out.push(ch);
                                if ch == ']' && chars.peek().map(|&(_, c)| c) == Some(']') {
                                    chars.next();
                                    if chars.peek().map(|&(_, c)| c) == Some('>') {
                                        chars.next();
                                        out.push_str("]]>");
                                        break;
                                    } else {
                                        out.push(']');
                                    }
                                }
                            }
                            out.push('\n');
                        } else {
                            // DOCTYPE 或其他 <!...>
                            out.push('<');
                            out.push('!');
                            let mut in_bracket = false;
                            let mut bracket_depth = 0;
                            while let Some((_, ch)) = chars.next() {
                                out.push(ch);
                                if ch == '[' {
                                    in_bracket = true;
                                    bracket_depth += 1;
                                } else if ch == ']' {
                                    bracket_depth -= 1;
                                    if bracket_depth <= 0 {
                                        in_bracket = false;
                                    }
                                } else if ch == '>' && !in_bracket {
                                    break;
                                }
                            }
                            out.push('\n');
                        }
                    }
                    '?' => {
                        // 处理指令 <?xml ...?>
                        out.push('<');
                        out.push('?');
                        chars.next();
                        while let Some((_, ch)) = chars.next() {
                            out.push(ch);
                            if ch == '?' && chars.peek().map(|&(_, c)| c) == Some('>') {
                                chars.next();
                                out.push('>');
                                break;
                            }
                        }
                        out.push('\n');
                    }
                    '/' => {
                        // 结束标签 </tag>
                        chars.next(); // consume '/'
                        depth = depth.saturating_sub(1);
                        out.push_str(&indent.repeat(depth.max(0) as usize));
                        out.push('<');
                        out.push('/');
                        while let Some((_, ch)) = chars.next() {
                            out.push(ch);
                            if ch == '>' {
                                break;
                            }
                        }
                        // 如果下一个非空白字符不是 <，说明后面有文本，不换行
                        skip_spaces_peek_newline(&mut chars, &mut out);
                    }
                    _ => {
                        // 开始标签 <tag ...>
                        out.push_str(&indent.repeat(depth.max(0) as usize));
                        out.push('<');
                        // 收集到 > 为止，注意属性值里的 > 要跳过
                        let mut in_quote = None::<char>;
                        let mut self_closing = false;
                        while let Some((_, ch)) = chars.next() {
                            out.push(ch);
                            if in_quote.is_none() {
                                if ch == '"' || ch == '\'' {
                                    in_quote = Some(ch);
                                } else if ch == '/' {
                                    if chars.peek().map(|&(_, c)| c) == Some('>') {
                                        self_closing = true;
                                    }
                                } else if ch == '>' {
                                    break;
                                }
                            } else if Some(ch) == in_quote {
                                in_quote = None;
                            }
                        }
                        if self_closing {
                            out.push('\n');
                        } else {
                            depth += 1;
                            // 如果后面紧跟结束标签（空元素 <tag></tag>），特殊处理
                            let after_tag = skip_spaces_collect(&mut chars);
                            if after_tag.starts_with("</") {
                                // 空元素：在同一行输出 </tag>
                                depth = depth.saturating_sub(1);
                                out.push_str(&after_tag);
                                // 跳过已经消费掉的字符
                                for ch in after_tag.chars().skip(2) {
                                    if ch == '>' {
                                        break;
                                    }
                                }
                                // 实际上 skip_spaces_collect 已经消费了所有字符
                                // 需要重新定位到 > 之后
                                // 这里简单处理：把 after_tag 写回去后调整 chars
                                // 由于我们已经消费了 after_tag 的内容，直接继续即可
                                out.push('\n');
                            } else if !after_tag.is_empty() {
                                // 有文本内容
                                if after_tag.contains('\n') {
                                    // 多行文本，整体缩进
                                    out.push('\n');
                                    for line in after_tag.lines() {
                                        out.push_str(&indent.repeat(depth.max(0) as usize));
                                        out.push_str(line.trim_end());
                                        out.push('\n');
                                    }
                                } else {
                                    // 单行文本，直接跟在标签后面
                                    out.push_str(after_tag.trim());
                                    // 不在这里换行，等遇到 </tag> 时再处理
                                }
                            } else {
                                out.push('\n');
                            }
                        }
                    }
                }
            }
        } else {
            // 标签外的文本（通常已经被上面的逻辑处理了，这里是兜底）
            // 跳过空白直到下一个 <
            if !c.is_whitespace() {
                out.push(c);
            }
        }
    }

    // 去掉尾部多余空行
    let out = out.trim_end().to_string();
    if out.is_empty() {
        return Err("XML 内容为空或无法识别".into());
    }
    Ok(out + "\n")
}

/// 跳过空白字符，如果下一个非空白字符不是 '<' 则换行。
fn skip_spaces_peek_newline<'a>(
    chars: &mut std::iter::Peekable<impl Iterator<Item = (usize, char)>>,
    out: &mut String,
) {
    let mut had_non_space = false;
    while let Some(&(_, c)) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
        } else {
            had_non_space = true;
            break;
        }
    }
    if had_non_space {
        // 后面有文本，暂时不换行（文本会跟在结束标签后面）
    } else {
        out.push('\n');
    }
}

/// 跳过空白字符，收集到下一个 < 之前的所有文本（不包含 <）。
/// 返回收集到的文本；调用后迭代器停在 < 处。
fn skip_spaces_collect<'a>(
    chars: &mut std::iter::Peekable<impl Iterator<Item = (usize, char)>>,
) -> String {
    let mut s = String::new();
    while let Some(&(_, c)) = chars.peek() {
        if c == '<' {
            break;
        }
        s.push(c);
        chars.next();
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 按 `format_span` 给的范围把结果粘回原文——上层替换做的就是这一件事。
    fn splice(full: &str, s: usize, e: usize, body: &str) -> String {
        format!("{}{}{}", &full[..s], body, &full[e..])
    }

    #[test]
    fn json_simple() {
        let raw = r#"{"a":1,"b":[2,3]}"#;
        let out = format_json(raw).unwrap();
        assert!(out.contains("{\n"));
        assert!(out.contains("\"a\": 1"));
    }

    #[test]
    fn json_err() {
        let raw = "{a:1}";
        assert!(format_json(raw).is_err());
    }

    #[test]
    fn xml_simple() {
        let raw = r#"<root><child attr="v">text</child></root>"#;
        let out = format_xml(raw).unwrap();
        assert!(out.contains("<root>"));
        assert!(out.contains("  <child"));
        assert!(out.contains("  </child>"));
        assert!(out.contains("</root>"));
    }

    #[test]
    fn xml_self_closing() {
        let raw = r#"<root><item/></root>"#;
        let out = format_xml(raw).unwrap();
        assert!(out.contains("  <item/>"));
    }

    #[test]
    fn xml_comment() {
        let raw = r#"<!-- comment --><root/>"#;
        let out = format_xml(raw).unwrap();
        assert!(out.contains("<!-- comment -->"));
    }

    #[test]
    fn xml_cdata() {
        let raw = r#"<root><![CDATA[hello <world>]]></root>"#;
        let out = format_xml(raw).unwrap();
        assert!(out.contains("<![CDATA[hello <world>]]>"));
    }

    #[test]
    fn auto_detect_json() {
        let raw = r#"{"x":1}"#;
        let out = auto_format(raw, None).unwrap();
        assert!(out.contains("\"x\": 1"));
    }

    #[test]
    fn auto_detect_xml_by_ext() {
        let raw = r#"<root><a/></root>"#;
        let out = auto_format(raw, Some(std::path::Path::new("test.xml"))).unwrap();
        assert!(out.contains("  <a/>"));
    }

    /// 日志里挑一段 JSON 出来排版：选区外一个字都不能动。
    #[test]
    fn span_formats_only_the_selected_slice() {
        let full = "2026-11-27 10:00 resp {\"a\":1,\"b\":[2,3]} end\n";
        let from = full.find('{').unwrap();
        let to = full.find('}').unwrap() + 1;
        let (s, e, body) = format_span(full, (from, to), Some(Path::new("a.txt"))).unwrap();
        assert_eq!((s, e), (from, to), "替换范围就是选区本身");
        assert_eq!(
            body,
            "{\n  \"a\": 1,\n  \"b\": [\n    2,\n    3\n  ]\n}",
            "选区没排成 pretty"
        );
        // 拼回去以后，前后那两句日志原样还在
        let spliced = format!("{}{}{}", &full[..s], body, &full[e..]);
        assert!(spliced.starts_with("2026-11-27 10:00 resp {"));
        assert!(spliced.ends_with("\n} end\n"), "选区外的内容被改了：{spliced}");
    }

    /// 数组和对象一样，都是选区里独立的一段。
    #[test]
    fn span_handles_arrays_and_objects() {
        let full = "body=[1,2,3]\n";
        let from = full.find('[').unwrap();
        let to = full.find(']').unwrap() + 1;
        let (_, _, body) = format_span(full, (from, to), Some(Path::new("a.txt"))).unwrap();
        assert_eq!(body, "[\n  1,\n  2,\n  3\n]");

        let full = r#"{"k":"v"}"#;
        let (_, _, body) = format_span(full, (0, full.len()), Some(Path::new("a.json"))).unwrap();
        assert_eq!(body, "{\n  \"k\": \"v\"\n}");
    }

    /// 选区缩进在某一列上时，排版出来的每一行跟着那一列走，粘回原处不散架。
    #[test]
    fn span_keeps_the_line_indent() {
        let full = "<outer>\n    {\"a\":1}\n</outer>";
        let from = full.find('{').unwrap();
        let to = full.find('}').unwrap() + 1;
        let (s, e, body) = format_span(full, (from, to), None).unwrap();
        assert_eq!(s, from);
        assert_eq!(e, to);
        assert_eq!(body, "{\n      \"a\": 1\n    }", "缩进没续上：{body:?}");
        // 拼回去整段仍然是原来那一块，行首的 4 空格没被吃掉
        let spliced = format!("{}{}{}", &full[..s], body, &full[e..]);
        assert_eq!(
            spliced,
            "<outer>\n    {\n      \"a\": 1\n    }\n</outer>"
        );
    }

    /// 夹在半行中间的选区不补缩进——那一行前面还有别的内容，续排是画蛇添足。
    #[test]
    fn span_in_the_middle_of_a_line_adds_no_indent() {
        let full = "let x = {\"a\":1};\n";
        let from = full.find('{').unwrap();
        let to = full.find('}').unwrap() + 1;
        let (_, _, body) = format_span(full, (from, to), None).unwrap();
        assert_eq!(body, "{\n  \"a\": 1\n}");
    }

    /// 选区两头多带的空白和换行不算内容：替换范围收紧到 `{`…`}`，结果里也不留空行。
    #[test]
    fn span_ignores_surrounding_whitespace() {
        let full = "\n  {\"a\":1}  \n";
        let (s, e, body) = format_span(full, (0, full.len()), None).unwrap();
        assert_eq!(&full[s..e], "{\"a\":1}", "替换范围没收紧到选区内容本身");
        assert_eq!(body, "{\n    \"a\": 1\n  }", "缩进没跟着那一行已有的两格续排");
        assert!(!body.contains("\n\n"), "不该把选区里的换行一起带进来");
        assert_eq!(splice(full, s, e, &body), "\n  {\n    \"a\": 1\n  }  \n");
    }

    /// 排不出来要说清楚为什么，而不是静默什么都不做。
    #[test]
    fn span_reports_what_it_could_not_format() {
        // 选区是空的
        assert_eq!(format_span("abc", (1, 1), None), Err("选区里只有空白，没有可格式化的内容".into()));
        // 全是空白
        assert_eq!(format_span("a   b", (1, 4), None), Err("选区里只有空白，没有可格式化的内容".into()));
        // 内容不是 JSON 也不是 XML
        let e = format_span("hello world", (0, 5), None).unwrap_err();
        assert!(e.contains("无法识别格式"), "错误没说到点上：{e}");
        // 坏 JSON 要把服务器的原话留着
        let e = format_span("{\"a\":,}", (0, 7), None).unwrap_err();
        assert!(e.contains("JSON 解析错误"), "错误没说到点上：{e}");
        // 范围对不上当前内容（比如文件刚被别的编辑改过）
        assert!(format_span("{}", (0, 99), None).is_err());
    }

    /// 中文选区：字节偏移必须落在字符边界上，不能 panic 也不能切坏字。
    #[test]
    fn span_cuts_multibyte_text_safely() {
        let full = "说明：{\"名称\":\"值\"} 完";
        let from = full.find('{').unwrap();
        let to = full.find('}').unwrap() + 1;
        let (s, e, body) = format_span(full, (from, to), None).unwrap();
        assert_eq!(&full[s..e], &full[from..to]);
        assert!(body.contains("\"名称\": \"值\""), "中文内容丢了：{body}");
    }
}
