use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    process::{Child, ChildStdout, Command, Stdio},
    thread::{self, JoinHandle},
};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, ValueEnum};
use flate2::read::ZlibDecoder;
use inno::{Inno, entry::FileLocation, header::Compression};
use lzma_rust2::{Lzma2Reader, LzmaReader};
use regex::Regex;

const DISK_MAGIC: &[u8; 8] = b"idska32\x1a";
const CHUNK_MAGIC: &[u8; 4] = b"zlb\x1a";
const DEFAULT_INSTALLER_DIR: &str = "/Users/jasonlee/Downloads/AGO_V3_Installer";
const DEFAULT_MAC_MOD_DIR: &str = "/Users/jasonlee/Library/Application Support/Steam/steamapps/common/Medieval II Total War/Medieval2Data/mods/AGO_V3";
const LARGE_BUFFER_LIMIT: u64 = 768 * 1024 * 1024;
const PROGRESS_INTERVAL: u64 = 1024 * 1024 * 1024;
const WINDOWS_GAME_ROOT_PREFIX: &str = "Medieval II Total War/";

#[derive(Parser, Debug)]
#[command(about = "Extract AGO's multi-part Inno installer on macOS without running Windows setup")]
struct Args {
    /// Directory containing Divide and Conquer AGO V3.exe and the -N.bin slices.
    #[arg(short, long, default_value = DEFAULT_INSTALLER_DIR)]
    installer_dir: PathBuf,

    /// Destination mod directory to write extracted files into.
    #[arg(short, long, default_value = DEFAULT_MAC_MOD_DIR)]
    output: PathBuf,

    /// Optional regex matched against normalized destination paths.
    #[arg(short, long)]
    filter: Option<Regex>,

    /// List matching files and chunk metadata without extracting.
    #[arg(long)]
    list: bool,

    /// Skip Windows-only binaries when extracting for native macOS play.
    #[arg(long)]
    skip_windows_binaries: bool,

    /// Allow very large single-file buffers. Needed if a file uses an instruction filter.
    #[arg(long)]
    allow_large_buffers: bool,

    /// Decompression backend. auto prefers native xz/liblzma when installed.
    #[arg(long, value_enum, default_value_t = Decoder::Auto)]
    decoder: Decoder,

    /// Route installer game-root entries into the macOS Medieval2Data root.
    ///
    /// Use this when --output is a macOS mod directory such as:
    ///   .../Medieval2Data/mods/AGO_V3
    ///
    /// Entries like "Medieval II Total War/data/..." are then written to:
    ///   .../Medieval2Data/data/...
    #[arg(long)]
    macos_native_layout: bool,

    /// Override the macOS game data root used by --macos-native-layout.
    #[arg(long)]
    game_data_root: Option<PathBuf>,

    /// Print each extracted file path.
    #[arg(long)]
    verbose: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum Decoder {
    Auto,
    Rust,
    Xz,
}

#[derive(Clone, Debug)]
struct Entry {
    destination: String,
    location_index: u32,
    location: FileLocation,
}

#[derive(Debug, Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct ChunkKey {
    first_slice: u32,
    last_slice: u32,
    start_offset: u64,
    original_size: u64,
}

struct ExtractOptions<'a> {
    installer_dir: &'a Path,
    output: &'a Path,
    allow_large_buffers: bool,
    decoder: Decoder,
    macos_native_layout: bool,
    game_data_root: Option<&'a Path>,
    verbose: bool,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let setup_exe = args.installer_dir.join("Divide and Conquer AGO V3.exe");

    let setup = File::open(&setup_exe)
        .with_context(|| format!("failed to open setup executable: {}", setup_exe.display()))?;
    let mut inno = Inno::new(setup).context("failed to parse Inno setup metadata")?;

    let entries = collect_entries(&mut inno, &args)?;
    if entries.is_empty() {
        bail!("no installer files matched the requested filter");
    }

    if args.list {
        list_entries(&entries);
        return Ok(());
    }

    fs::create_dir_all(&args.output).with_context(|| {
        format!(
            "failed to create output directory: {}",
            args.output.display()
        )
    })?;
    extract_entries(
        entries,
        ExtractOptions {
            installer_dir: &args.installer_dir,
            output: &args.output,
            allow_large_buffers: args.allow_large_buffers,
            decoder: args.decoder,
            macos_native_layout: args.macos_native_layout,
            game_data_root: args.game_data_root.as_deref(),
            verbose: args.verbose,
        },
    )
}

fn collect_entries<R: Read + Seek>(inno: &mut Inno<R>, args: &Args) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();

    for file in inno.file_entries() {
        let Some(destination) = file.normalized_destination() else {
            continue;
        };

        if args.skip_windows_binaries && is_windows_binary(&destination) {
            continue;
        }

        if let Some(filter) = &args.filter
            && !filter.is_match(&destination)
        {
            continue;
        }

        let location_index = file.location();
        let location = *inno
            .file_locations()
            .get(location_index as usize)
            .ok_or_else(|| anyhow!("missing file location index {location_index}"))?;

        entries.push(Entry {
            destination,
            location_index,
            location,
        });
    }

    entries.sort_by(|a, b| {
        chunk_key(&a.location)
            .cmp(&chunk_key(&b.location))
            .then_with(|| a.location.file().offset().cmp(&b.location.file().offset()))
            .then_with(|| a.location.file().size().cmp(&b.location.file().size()))
            .then_with(|| a.destination.cmp(&b.destination))
    });

    Ok(entries)
}

fn list_entries(entries: &[Entry]) {
    let mut chunks = BTreeMap::<ChunkKey, usize>::new();
    let mut total_size = 0u64;
    for entry in entries {
        *chunks.entry(chunk_key(&entry.location)).or_default() += 1;
        total_size += entry.location.file().size();
        println!(
            "loc={:<6} offset={:<12} size={:<12} {}",
            entry.location_index,
            entry.location.file().offset(),
            entry.location.file().size(),
            entry.destination
        );
    }

    eprintln!("matched files: {}", entries.len());
    eprintln!("matched uncompressed bytes: {}", total_size);
    for (chunk, count) in chunks {
        eprintln!(
            "chunk slices={}..{} start={} compressed={} files={}",
            chunk.first_slice, chunk.last_slice, chunk.start_offset, chunk.original_size, count
        );
    }
}

fn extract_entries(entries: Vec<Entry>, options: ExtractOptions<'_>) -> Result<()> {
    let ExtractOptions {
        installer_dir,
        output,
        allow_large_buffers,
        decoder,
        macos_native_layout,
        game_data_root,
        verbose,
    } = options;

    let mut by_chunk = BTreeMap::<ChunkKey, Vec<Entry>>::new();
    for entry in entries {
        by_chunk
            .entry(chunk_key(&entry.location))
            .or_default()
            .push(entry);
    }
    let output_layout = OutputLayout::new(output, macos_native_layout, game_data_root)?;

    let mut written_files = 0usize;
    let mut written_bytes = 0u64;

    for (chunk, mut entries) in by_chunk {
        entries.sort_by(|a, b| {
            a.location
                .file()
                .offset()
                .cmp(&b.location.file().offset())
                .then_with(|| a.location.file().size().cmp(&b.location.file().size()))
                .then_with(|| a.destination.cmp(&b.destination))
        });

        eprintln!(
            "extracting chunk slices={}..{} start={} compressed={} files={}",
            chunk.first_slice,
            chunk.last_slice,
            chunk.start_offset,
            chunk.original_size,
            entries.len()
        );

        let compression = entries[0].location.chunk().compression();
        let compressed = ExternalChunkPayload::open(installer_dir, &entries[0].location)?;
        let mut reader = decompressor(compressed, compression, decoder)?;
        let mut current_offset = 0u64;
        let mut next_progress = PROGRESS_INTERVAL;
        let mut cached_location_index = None::<u32>;
        let mut cached_data = Vec::new();

        for (index, entry) in entries.iter().enumerate() {
            let file_meta = entry.location.file();
            let target_offset = file_meta.offset();
            // Inno can store one physical copy and point several destinations at
            // the same location index. Adjacent entries that share that index reuse
            // the bytes we already read, because the solid stream cannot seek
            // backwards to re-read them.
            let next_entry_uses_same_data = entries
                .get(index + 1)
                .is_some_and(|next| next.location_index == entry.location_index);

            let data = if file_meta.size() == 0 {
                // Zero-byte files carry no data of their own. Inno assigns them the
                // decompressed offset of an adjacent file, so a 0-byte entry can sort
                // *after* a larger file at the same offset. Emit it as empty without
                // touching the solid stream — otherwise we'd either bail trying to
                // "seek backwards" or copy the neighbouring file's bytes into it.
                let data: Vec<u8> = Vec::new();
                file_meta
                    .validate_checksum(&data)
                    .with_context(|| format!("checksum mismatch for {}", entry.destination))?;
                data
            } else if cached_location_index == Some(entry.location_index) {
                let data = cached_data.clone();
                file_meta
                    .validate_checksum(&data)
                    .with_context(|| format!("checksum mismatch for {}", entry.destination))?;
                if !next_entry_uses_same_data {
                    cached_location_index = None;
                    cached_data.clear();
                }
                data
            } else {
                if target_offset < current_offset {
                    bail!(
                        "cannot seek backwards in solid chunk for {} (target {}, current {})",
                        entry.destination,
                        target_offset,
                        current_offset
                    );
                }
                skip_to_offset(
                    &mut reader,
                    &mut current_offset,
                    target_offset,
                    &mut next_progress,
                )
                .with_context(|| format!("failed to skip to {}", entry.destination))?;

                if file_meta.size() > LARGE_BUFFER_LIMIT && !allow_large_buffers {
                    bail!(
                        "{} is {} bytes; rerun with --allow-large-buffers or add a narrower --filter",
                        entry.destination,
                        file_meta.size()
                    );
                }

                let mut data = vec![0; file_meta.size() as usize];
                reader
                    .read_exact(&mut data)
                    .with_context(|| format!("failed to read {}", entry.destination))?;
                current_offset += file_meta.size();
                report_progress(current_offset, &mut next_progress);

                if let std::borrow::Cow::Owned(decoded) = file_meta
                    .compression_filter()
                    .decode(&mut data)
                    .with_context(|| {
                        format!(
                            "failed to decode instruction filter for {}",
                            entry.destination
                        )
                    })?
                {
                    data = decoded;
                }

                file_meta
                    .validate_checksum(&data)
                    .with_context(|| format!("checksum mismatch for {}", entry.destination))?;

                if next_entry_uses_same_data {
                    cached_location_index = Some(entry.location_index);
                    cached_data = data.clone();
                } else {
                    cached_location_index = None;
                    cached_data.clear();
                }
                data
            };

            let out_path = output_layout.path_for(&entry.destination)?;
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("failed to create {}", parent.display()))?;
            }
            let mut out = File::create(&out_path)
                .with_context(|| format!("failed to create {}", out_path.display()))?;
            out.write_all(&data)
                .with_context(|| format!("failed to write {}", out_path.display()))?;
            written_files += 1;
            written_bytes += data.len() as u64;
            if verbose {
                println!("wrote {}", out_path.display());
            }
        }
    }

    eprintln!(
        "extraction complete: wrote {} files ({:.2} GiB)",
        written_files,
        written_bytes as f64 / PROGRESS_INTERVAL as f64
    );

    Ok(())
}

#[derive(Debug)]
struct OutputLayout {
    mod_root: PathBuf,
    game_data_root: Option<PathBuf>,
}

impl OutputLayout {
    fn new(
        mod_root: &Path,
        macos_native_layout: bool,
        game_data_root: Option<&Path>,
    ) -> Result<Self> {
        let game_data_root = if macos_native_layout {
            let root = match game_data_root {
                Some(root) => root.to_path_buf(),
                None => infer_macos_game_data_root(mod_root)?,
            };
            eprintln!(
                "macOS native layout: game-root installer files -> {}",
                root.display()
            );
            Some(root)
        } else {
            None
        };

        Ok(Self {
            mod_root: mod_root.to_path_buf(),
            game_data_root,
        })
    }

    fn path_for(&self, destination: &str) -> Result<PathBuf> {
        if let Some(game_data_root) = &self.game_data_root
            && let Some(game_relative) = destination.strip_prefix(WINDOWS_GAME_ROOT_PREFIX)
        {
            return safe_join(game_data_root, game_relative);
        }

        safe_join(&self.mod_root, destination)
    }
}

fn infer_macos_game_data_root(mod_root: &Path) -> Result<PathBuf> {
    let mods_dir = mod_root.parent().ok_or_else(|| {
        anyhow!(
            "cannot infer macOS game data root from {}; pass --game-data-root",
            mod_root.display()
        )
    })?;

    if mods_dir.file_name().and_then(|name| name.to_str()) != Some("mods") {
        bail!(
            "--macos-native-layout expects --output to be inside a mods directory; got {}. Pass --game-data-root to override.",
            mod_root.display()
        );
    }

    mods_dir.parent().map(Path::to_path_buf).ok_or_else(|| {
        anyhow!(
            "cannot infer macOS game data root from {}; pass --game-data-root",
            mod_root.display()
        )
    })
}

fn safe_join(root: &Path, relative: &str) -> Result<PathBuf> {
    let relative_path = Path::new(relative);
    if relative_path.is_absolute() {
        bail!("refusing absolute installer path: {relative}");
    }

    let mut clean = PathBuf::new();
    for component in relative_path.components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("refusing unsafe installer path: {relative}");
            }
        }
    }

    Ok(root.join(clean))
}

fn chunk_key(location: &FileLocation) -> ChunkKey {
    let chunk = location.chunk();
    ChunkKey {
        first_slice: chunk.first_slice(),
        last_slice: chunk.last_slice(),
        start_offset: chunk.start_offset(),
        original_size: chunk.original_size(),
    }
}

fn is_windows_binary(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".exe")
        || lower.ends_with(".dll")
        || lower.ends_with(".pdb")
        || lower.ends_with(".bat")
        || lower.ends_with(".cmd")
}

fn decompressor<R: Read + Send + 'static>(
    mut reader: R,
    compression: Compression,
    decoder: Decoder,
) -> Result<Box<dyn Read>> {
    match compression {
        Compression::Stored => Ok(Box::new(reader)),
        Compression::Zlib => Ok(Box::new(ZlibDecoder::new(reader))),
        Compression::LZMA1 => {
            if matches!(decoder, Decoder::Xz)
                || matches!(decoder, Decoder::Auto)
                    && Command::new("xz").arg("--version").output().is_ok()
            {
                return xz_lzma_reader(reader);
            }

            let mut header = [0u8; 5];
            reader.read_exact(&mut header)?;
            let props = header[0];
            let dict_size = u32::from_le_bytes([header[1], header[2], header[3], header[4]]);
            Ok(Box::new(LzmaReader::new_with_props(
                reader,
                u64::MAX,
                props,
                dict_size,
                None,
            )?))
        }
        Compression::LZMA2 => {
            let mut prop = [0u8; 1];
            reader.read_exact(&mut prop)?;
            let dict_size = lzma2_dict_size(prop[0])?;
            Ok(Box::new(Lzma2Reader::new(reader, dict_size, None)))
        }
        other => bail!("unsupported compression: {other:?}"),
    }
}

fn xz_lzma_reader<R: Read + Send + 'static>(mut reader: R) -> Result<Box<dyn Read>> {
    let mut lzma_props = [0u8; 5];
    reader.read_exact(&mut lzma_props)?;

    let mut child = Command::new("xz")
        .args(["-dc", "--format=lzma"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("failed to start xz decoder")?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("failed to open xz stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("failed to open xz stdout"))?;

    let feeder = thread::spawn(move || -> io::Result<()> {
        stdin.write_all(&lzma_props)?;
        stdin.write_all(&[0xFF; 8])?; // unknown uncompressed size in .lzma header
        match io::copy(&mut reader, &mut stdin) {
            Ok(_) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            Err(err) => Err(err),
        }
    });

    Ok(Box::new(XzReader {
        stdout,
        child,
        feeder: Some(feeder),
    }))
}

struct XzReader {
    stdout: ChildStdout,
    child: Child,
    feeder: Option<JoinHandle<io::Result<()>>>,
}

impl Read for XzReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stdout.read(buf)
    }
}

impl Drop for XzReader {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(feeder) = self.feeder.take() {
            let _ = feeder.join();
        }
    }
}

fn lzma2_dict_size(prop: u8) -> Result<u32> {
    if prop > 40 {
        bail!("invalid LZMA2 dictionary size property: {prop}");
    }
    Ok(if prop == 40 {
        u32::MAX
    } else {
        let base = 2 | u32::from(prop & 1);
        base << (u32::from(prop) / 2 + 11)
    })
}

fn skip_to_offset<R: Read>(
    reader: &mut R,
    current_offset: &mut u64,
    target_offset: u64,
    next_progress: &mut u64,
) -> io::Result<()> {
    let mut buf = [0u8; 1024 * 1024];
    while *current_offset < target_offset {
        let to_read = (target_offset - *current_offset).min(buf.len() as u64) as usize;
        reader.read_exact(&mut buf[..to_read])?;
        *current_offset += to_read as u64;
        report_progress(*current_offset, next_progress);
    }
    Ok(())
}

fn report_progress(current_offset: u64, next_progress: &mut u64) {
    while current_offset >= *next_progress {
        eprintln!(
            "decompressed {:.1} GiB...",
            *next_progress as f64 / PROGRESS_INTERVAL as f64
        );
        *next_progress += PROGRESS_INTERVAL;
    }
}

#[allow(dead_code)]
fn copy_exact<R: Read, W: Write>(reader: &mut R, writer: &mut W, mut bytes: u64) -> io::Result<()> {
    let mut buf = [0u8; 1024 * 1024];
    while bytes > 0 {
        let to_read = bytes.min(buf.len() as u64) as usize;
        reader.read_exact(&mut buf[..to_read])?;
        writer.write_all(&buf[..to_read])?;
        bytes -= to_read as u64;
    }
    Ok(())
}

struct ExternalChunkPayload {
    installer_dir: PathBuf,
    last_slice: u32,
    current_slice: u32,
    current_file: BufReader<File>,
    remaining: u64,
}

impl ExternalChunkPayload {
    fn open(installer_dir: &Path, location: &FileLocation) -> Result<Self> {
        let chunk = location.chunk();
        if chunk.is_encrypted() {
            bail!("encrypted chunks are not supported");
        }

        let first_slice = chunk.first_slice();
        let last_slice = chunk.last_slice();
        let mut current_file = open_slice(installer_dir, first_slice)?;
        current_file.seek(SeekFrom::Start(chunk.start_offset()))?;

        let mut magic = [0u8; 4];
        current_file.read_exact(&mut magic)?;
        if &magic != CHUNK_MAGIC {
            bail!(
                "invalid chunk magic in slice {} at offset {}: expected {:?}, got {:02X?}",
                first_slice + 1,
                chunk.start_offset(),
                CHUNK_MAGIC,
                magic
            );
        }

        Ok(Self {
            installer_dir: installer_dir.to_path_buf(),
            last_slice,
            current_slice: first_slice,
            current_file,
            remaining: chunk.original_size(),
        })
    }

    fn advance_slice(&mut self) -> io::Result<bool> {
        if self.current_slice >= self.last_slice {
            return Ok(false);
        }
        self.current_slice += 1;
        self.current_file = open_slice(&self.installer_dir, self.current_slice)
            .map_err(|err| io::Error::new(io::ErrorKind::NotFound, err))?;
        self.current_file.seek(SeekFrom::Start(12))?;
        Ok(true)
    }
}

impl Read for ExternalChunkPayload {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 || buf.is_empty() {
            return Ok(0);
        }

        loop {
            let limit = buf
                .len()
                .min(self.remaining.min(usize::MAX as u64) as usize);
            match self.current_file.read(&mut buf[..limit])? {
                0 => {
                    if !self.advance_slice()? {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            format!(
                                "chunk ended with {} bytes remaining after slice {}",
                                self.remaining,
                                self.current_slice + 1
                            ),
                        ));
                    }
                }
                n => {
                    self.remaining -= n as u64;
                    return Ok(n);
                }
            }
        }
    }
}

fn open_slice(installer_dir: &Path, slice: u32) -> Result<BufReader<File>> {
    let path = installer_dir.join(format!("Divide and Conquer AGO V3-{}.bin", slice + 1));
    let mut file =
        File::open(&path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut magic = [0u8; 8];
    file.read_exact(&mut magic)?;
    if &magic != DISK_MAGIC {
        bail!("invalid disk magic in {}: {:02X?}", path.display(), magic);
    }
    Ok(BufReader::with_capacity(1024 * 1024, file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_windows_binaries_case_insensitively() {
        assert!(is_windows_binary("M2TWEOP_GUI.EXE"));
        assert!(is_windows_binary("Medieval II Total War/dsound.dll"));
        assert!(is_windows_binary("tools/run.BAT"));
        assert!(!is_windows_binary("data/sounds/Music.dat"));
        assert!(!is_windows_binary("AGO.cfg"));
    }

    #[test]
    fn safe_join_rejects_unsafe_installer_paths() {
        assert!(safe_join(Path::new("/root"), "../escape.txt").is_err());
        assert!(safe_join(Path::new("/root"), "/absolute.txt").is_err());
        assert_eq!(
            safe_join(Path::new("/root"), "./data/file.txt").unwrap(),
            Path::new("/root/data/file.txt")
        );
    }

    #[test]
    fn normal_layout_keeps_windows_game_root_prefix_inside_mod_folder() {
        let layout =
            OutputLayout::new(Path::new("/game/Medieval2Data/mods/AGO_V3"), false, None).unwrap();

        assert_eq!(
            layout
                .path_for("Medieval II Total War/data/models_missile/javelin.cas")
                .unwrap(),
            Path::new(
                "/game/Medieval2Data/mods/AGO_V3/Medieval II Total War/data/models_missile/javelin.cas"
            )
        );
    }

    #[test]
    fn macos_layout_routes_windows_game_root_entries_to_medieval2data() {
        let layout =
            OutputLayout::new(Path::new("/game/Medieval2Data/mods/AGO_V3"), true, None).unwrap();

        assert_eq!(
            layout
                .path_for("Medieval II Total War/data/models_missile/javelin.cas")
                .unwrap(),
            Path::new("/game/Medieval2Data/data/models_missile/javelin.cas")
        );
        assert_eq!(
            layout
                .path_for("data/world/maps/base/map_regions.tga")
                .unwrap(),
            Path::new("/game/Medieval2Data/mods/AGO_V3/data/world/maps/base/map_regions.tga")
        );
    }

    #[test]
    fn macos_layout_allows_explicit_game_data_root() {
        let layout = OutputLayout::new(
            Path::new("/tmp/custom-mod-output"),
            true,
            Some(Path::new("/game/Medieval2Data")),
        )
        .unwrap();

        assert_eq!(
            layout.path_for("Medieval II Total War/alsoft.ini").unwrap(),
            Path::new("/game/Medieval2Data/alsoft.ini")
        );
    }
}
