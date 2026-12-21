//! Byte windows for large logs. The continuation token describes metadata,
//! never an editable revision; computing the latter would require a full read.
use super::*;
use russh_sftp::protocol::FileAttributes;
use tiny_shell_mcp::contracts::ReadFileChunk;
use tokio::io::AsyncSeekExt as _;

fn snapshot(path: &str, meta: &FileAttributes) -> Result<(u64, String)> {
    if query::kind(meta) != "file" {
        return Err(Failure::new("NOT_A_FILE"));
    }
    let size = meta.size.ok_or_else(|| Failure::new("FILE_ERROR"))?;
    let stamp = json!([path, size, meta.mtime, meta.permissions]).to_string();
    Ok((
        size,
        format!("chunk-{}", hex::encode(Sha256::digest(stamp.as_bytes()))),
    ))
}

fn window(
    mut bytes: &[u8],
    mut start: u64,
    size: u64,
    tail: Option<usize>,
) -> Result<(u64, &str, bool)> {
    let invalid = || Failure::new("CHUNK_ENCODING");
    if bytes.contains(&0) {
        return Err(invalid());
    }
    if tail.is_some() && start > 0 {
        let skip = bytes.iter().take_while(|b| **b & 0xc0 == 0x80).count();
        if skip > 3 || skip == bytes.len() {
            return Err(invalid());
        }
        start += skip as u64;
        bytes = &bytes[skip..];
    }
    let mut text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(e)
            if e.error_len().is_none()
                && start + (bytes.len() as u64) < size
                && e.valid_up_to() > 0 =>
        {
            std::str::from_utf8(&bytes[..e.valid_up_to()]).map_err(|_| invalid())?
        }
        Err(_) => return Err(invalid()),
    };
    let mut short = false;
    if let Some(lines) = tail {
        if let Some((at, _)) = text
            .strip_suffix('\n')
            .unwrap_or(text)
            .rmatch_indices('\n')
            .nth(lines.saturating_sub(1))
        {
            text = &text[at + 1..];
            start += (at + 1) as u64;
        } else {
            short = start > 0;
        }
    }
    // Account for JSON escaping now, before returning a continuation offset.
    // Generic context trimming later must not silently skip unread bytes.
    while json!(text).to_string().len() > 48 * 1024 {
        if tail.is_some() {
            let cut = text.ceil_char_boundary(text.len() / 2);
            start += cut as u64;
            text = &text[cut..];
            short = true;
        } else {
            text = &text[..text.floor_char_boundary(text.len() / 2)];
        }
    }
    Ok((start, text, short))
}

pub(super) async fn chunk(sftp: &SftpSession, p: &ReadFileChunk) -> Result<Value> {
    no_links(sftp, &p.path, false).await?;
    let io = |_| Failure::new("FILE_ERROR");
    let meta = sftp.symlink_metadata(&p.path).await.map_err(io)?;
    let (size, token) = snapshot(&p.path, &meta)?;
    if p.snapshot.as_ref().is_some_and(|s| *s != token) {
        return Err(Failure::new("FILE_CONFLICT"));
    }
    let length = p.max_bytes as u64;
    let start = if p.tail_lines.is_some() {
        size.saturating_sub(length)
    } else {
        p.offset.unwrap_or_default()
    };
    if start > size {
        return Err(Failure::new("INVALID_ARGUMENT"));
    }
    let n = length.min(size - start) as usize;
    let mut stream = sftp.open(&p.path).await.map_err(io)?;
    stream
        .seek(std::io::SeekFrom::Start(start))
        .await
        .map_err(|_| Failure::new("FILE_ERROR"))?;
    let mut bytes = vec![0; n];
    stream
        .read_exact(&mut bytes)
        .await
        .map_err(|_| Failure::new("FILE_CONFLICT"))?;
    let current = sftp.symlink_metadata(&p.path).await.map_err(io)?;
    if snapshot(&p.path, &current)?.1 != token {
        return Err(Failure::new("FILE_CONFLICT"));
    }
    let (offset, content, tail_truncated) = window(&bytes, start, size, p.tail_lines)?;
    let end = offset + content.len() as u64;
    Ok(
        json!({"offset":offset,"next_offset":(end<size).then_some(end),"size":size,
        "snapshot":token,"partial":offset!=0 || end<size,"tail_truncated":tail_truncated,
        "content":content,"encoding":"UTF-8","read_only":true}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjacent_chunks_keep_all_code_points_and_tail_counts_real_lines() {
        let bytes = "ab中文\r\n末行\n".as_bytes();
        let (start, a, _) = window(&bytes[..4], 0, bytes.len() as u64, None).unwrap();
        assert_eq!((start, a), (0, "ab"));
        let (_, b, _) =
            window(&bytes[a.len()..], a.len() as u64, bytes.len() as u64, None).unwrap();
        assert_eq!(format!("{a}{b}").as_bytes(), bytes);
        let (_, tail, short) = window(&bytes[3..], 3, bytes.len() as u64, Some(1)).unwrap();
        assert_eq!(tail, "末行\n");
        assert!(!short);
        let (_, tail, short) = window(b"partial", 50, 57, Some(3)).unwrap();
        assert_eq!(tail, "partial");
        assert!(short);
        assert!(window(b"a\0b", 0, 3, None).is_err());
        assert!(window(&[255], 0, 1, None).is_err());
    }

    #[test]
    fn serialized_context_budget_never_skips_an_escaped_part_of_a_log() {
        let bytes = vec![b'"'; 65536];
        let (start, chunk, _) = window(&bytes, 0, bytes.len() as u64, None).unwrap();
        assert_eq!(start, 0);
        assert!(!chunk.is_empty());
        assert!(chunk.len() < bytes.len());
        assert!(json!(chunk).to_string().len() <= 48 * 1024);
    }
}
