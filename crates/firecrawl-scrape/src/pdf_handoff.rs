//! Recover an incomplete network PDF using one bounded, prefix-checked retry.
use crate::{
  download::{self, DownloadedTempFile},
  meta::ScrapeMeta,
  pdf::{PDF_DOWNLOAD_MAX_FILE_SIZE, TempPdf, is_pdf_buffer, sniff_pdf_header},
};
use std::{io, time::Duration};
use tokio::{
  fs::File,
  io::{AsyncReadExt, AsyncSeekExt},
};

fn has_eof(tail: &[u8]) -> bool {
  tail
    .windows(5)
    .rposition(|s| s == b"%%EOF")
    .is_some_and(|pos| {
      tail
        .iter()
        .skip(pos.saturating_add(5))
        .all(|b| b.is_ascii_whitespace() || *b == 0)
    })
}

async fn complete(file: &mut File) -> io::Result<bool> {
  let total = file.metadata().await?.len();
  let offset = total.saturating_sub(4096);
  file.seek(io::SeekFrom::Start(offset)).await?;
  let mut tail = vec![0; total.saturating_sub(offset) as usize];
  file.read_exact(&mut tail).await?;
  file.rewind().await?;
  Ok(has_eof(&tail))
}

async fn same_prefix(
  mut original: impl AsyncReadExt + Unpin,
  mut replacement: impl AsyncReadExt + Unpin,
) -> io::Result<bool> {
  let mut a = vec![0; 65536];
  let mut b = vec![0; 65536];
  loop {
    let n = original.read(&mut a).await?;
    if n == 0 {
      return Ok(replacement.read(&mut b).await? > 0);
    }
    let Some(chunk) = b.get_mut(..n) else {
      return Ok(false);
    };
    replacement.read_exact(chunk).await?;
    if a.get(..n) != Some(&*chunk) {
      return Ok(false);
    }
  }
}

pub(crate) async fn recover(
  meta: &ScrapeMeta,
  first: &DownloadedTempFile,
) -> Option<(DownloadedTempFile, TempPdf)> {
  if first.status_code != 200
    || meta.internal.uploaded_file.is_some()
    || meta.options.location.is_some()
    || meta
      .options
      .headers
      .iter()
      .flatten()
      .any(|(k, _)| !k.eq_ignore_ascii_case("accept"))
    || !is_pdf_buffer(&sniff_pdf_header(&first.path).ok()?)
  {
    return None;
  }
  let mut original = File::open(&first.path).await.ok()?;
  if complete(&mut original).await.ok()? {
    return None;
  }
  let budget = Duration::from_millis(meta.options.timeout.unwrap_or(300_000))
    .saturating_sub(meta.started.elapsed())
    .min(Duration::from_secs(10));
  if budget.is_zero() {
    return None;
  }
  tokio::time::timeout(budget, async {
    let next = download::download_file_to_temp(meta, Some(PDF_DOWNLOAD_MAX_FILE_SIZE))
      .await
      .ok()?;
    let guard = TempPdf(next.path.clone());
    if next.status_code != 200 || next.url != first.url {
      return None;
    }
    let mut candidate = File::open(&next.path).await.ok()?;
    if !complete(&mut candidate).await.ok()? || !same_prefix(original, candidate).await.ok()? {
      return None;
    }
    Some((next, guard))
  })
  .await
  .ok()
  .flatten()
}

#[cfg(test)]
mod tests {
  use super::*;
  #[tokio::test]
  async fn revision_must_be_complete_and_extend_the_same_file() -> io::Result<()> {
    assert!(has_eof(b"%PDF\n%%EOF\n\0 \r"));
    assert!(!has_eof(b"%%EOF\n2 0 obj"));
    assert!(!has_eof(b"%%EO"));
    assert!(has_eof(b"%%EOF\n2 0 obj\n%%EOF"));
    let a = vec![2; 150000];
    let mut b = a.clone();
    assert!(!same_prefix(&a[..], &b[..]).await?);
    b.push(0);
    assert!(same_prefix(&a[..], &b[..]).await?);
    b[66000] = 1;
    assert!(!same_prefix(&a[..], &b[..]).await?);
    Ok(())
  }
}
