pub use super::image_mime::detect_supported_image_mime_type;

/// The open is bounded by the filesystem answer deadline: an open the filesystem does not answer fails with a
/// `FilesystemNotAnsweringError` naming the path, and a handle that arrives late is closed (senpi#6736).
pub async fn detect_supported_image_mime_type_from_file(
    path: &std::path::Path,
) -> Result<Option<&'static str>, maho_machine_ops::MachineOpError> {
    use tokio::io::AsyncReadExt;
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    let mut file = maho_machine_ops::open_answered(path, &options, None).await?;
    let mut buffer = [0; super::image_mime::IMAGE_TYPE_SNIFF_BYTES];
    let count = file.read(&mut buffer).await.map_err(|error| {
        maho_machine_ops::MachineOpError::from_io(&error, Some("read"), Some(path))
    })?;
    Ok(detect_supported_image_mime_type(&buffer[..count]))
}
