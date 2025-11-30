use clap::{Parser, Subcommand};
use futures::stream::{self, StreamExt};
use indicatif::{ProgressBar, ProgressStyle};
use reqwest::Client;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::Mutex;

static COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Parser, Debug)]
#[command(name = "cdn-pdf-checker")]
#[command(about = "Check and download PDFs from 42's CDN")]
struct Args {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Fetch valid PDF URLs and save them to a file
    Fetch {
        /// Starting number for the PDF IDs
        #[arg(short, long, default_value_t = 1)]
        start: u32,

        /// Ending number for the PDF IDs
        #[arg(short, long, default_value_t = 200000)]
        end: u32,

        /// Number of concurrent requests
        #[arg(short, long, default_value_t = 500)]
        concurrency: usize,

        /// Output file for valid URLs
        #[arg(short, long, default_value = "valid_urls.txt")]
        output: String,

        /// Request timeout in seconds
        #[arg(short, long, default_value_t = 10)]
        timeout: u64,
    },
    /// Download PDFs from a URL list and rename them based on their title
    Download {
        /// Input file containing URLs (one per line)
        #[arg(short, long, default_value = "valid_urls.txt")]
        input: String,

        /// Output directory for downloaded PDFs
        #[arg(short, long, default_value = "pdfs")]
        output_dir: String,

        /// Number of concurrent downloads
        #[arg(short, long, default_value_t = 10)]
        concurrency: usize,

        /// Request timeout in seconds
        #[arg(short, long, default_value_t = 60)]
        timeout: u64,
    },
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();

    match args.command {
        Commands::Fetch {
            start,
            end,
            concurrency,
            output,
            timeout,
        } => {
            fetch_urls(start, end, concurrency, output, timeout).await?;
        }
        Commands::Download {
            input,
            output_dir,
            concurrency,
            timeout,
        } => {
            download_pdfs(input, output_dir, concurrency, timeout).await?;
        }
    }

    Ok(())
}

async fn fetch_urls(
    start: u32,
    end: u32,
    concurrency: usize,
    output: String,
    timeout: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    println!("Starting PDF URL checker");
    println!("Range: {} to {}", start, end);
    println!("Concurrency: {}", concurrency);
    println!("Output file: {}", output);
    println!();

    let client = Client::builder()
        .timeout(Duration::from_secs(timeout))
        .pool_max_idle_per_host(concurrency)
        .pool_idle_timeout(Duration::from_secs(30))
        .build()?;

    let file = File::create(&output)?;
    let writer = Arc::new(Mutex::new(BufWriter::new(file)));

    let total = end - start + 1;
    let progress = ProgressBar::new(total as u64);
    progress.set_style(
        ProgressStyle::default_bar()
            .template("{spinner:.green} [{elapsed_precise}] [{bar:50.cyan/blue}] {pos}/{len} ({percent}%) ETA: {eta} | Valid: {msg}")
            .unwrap()
            .progress_chars("=>-"),
    );

    let valid_count = Arc::new(Mutex::new(0u32));

    let numbers: Vec<u32> = (start..=end).collect();

    stream::iter(numbers)
        .map(|num| {
            let client = client.clone();
            let writer = writer.clone();
            let progress = progress.clone();
            let valid_count = valid_count.clone();

            async move {
                let url = format!(
                    "https://cdn.intra.42.fr/pdf/pdf/{}/en.subject.pdf",
                    num
                );

                let result = client.head(&url).send().await;

                match result {
                    Ok(response) => {
                        if response.status().is_success() {
                            let mut w = writer.lock().await;
                            let _ = writeln!(w, "{}", url);
                            let mut count = valid_count.lock().await;
                            *count += 1;
                            progress.set_message(format!("{}", *count));
                        }
                    }
                    Err(_) => {}
                }

                progress.inc(1);
            }
        })
        .buffer_unordered(concurrency)
        .collect::<Vec<()>>()
        .await;

    let mut w = writer.lock().await;
    w.flush()?;

    progress.finish_with_message(format!("{} valid URLs found", *valid_count.lock().await));

    println!("\nDone! Valid URLs saved to {}", output);

    Ok(())
}

async fn download_pdfs(
    input: String,
    output_dir: String,
    concurrency: usize,
    timeout: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    // Read URLs from input file
    let file = File::open(&input)?;
    let reader = BufReader::new(file);
    let urls: Vec<String> = reader.lines().filter_map(|l| l.ok()).collect();

    if urls.is_empty() {
        println!("No URLs found in {}", input);
        return Ok(());
    }

    // Create output directory
    fs::create_dir_all(&output_dir)?;

    println!("Starting PDF downloader");
    println!("Input file: {}", input);
    println!("Output directory: {}", output_dir);
    println!("URLs to download: {}", urls.len());
    println!("Concurrency: {}", concurrency);
    println!();

    let client = Client::builder()
        .timeout(Duration::from_secs(timeout))
        .pool_max_idle_per_host(concurrency)
        .pool_idle_timeout(Duration::from_secs(30))
        .build()?;

    let progress = ProgressBar::new(urls.len() as u64);
    progress.set_style(
        ProgressStyle::default_bar()
            .template("{spinner:.green} [{elapsed_precise}] [{bar:50.cyan/blue}] {pos}/{len} ({percent}%) ETA: {eta} | Downloaded: {msg}")
            .unwrap()
            .progress_chars("=>-"),
    );

    let download_count = Arc::new(Mutex::new(0u32));
    let name_counts: Arc<Mutex<HashMap<String, u32>>> = Arc::new(Mutex::new(HashMap::new()));
    let output_dir = Arc::new(output_dir);

    stream::iter(urls)
        .map(|url| {
            let client = client.clone();
            let progress = progress.clone();
            let download_count = download_count.clone();
            let name_counts = name_counts.clone();
            let output_dir = output_dir.clone();

            async move {
                if let Err(e) = download_and_rename_pdf(
                    &client,
                    &url,
                    &output_dir,
                    &name_counts,
                )
                .await
                {
                    progress.println(format!("Error downloading {}: {}", url, e));
                } else {
                    let mut count = download_count.lock().await;
                    *count += 1;
                    progress.set_message(format!("{}", *count));
                }

                progress.inc(1);
            }
        })
        .buffer_unordered(concurrency)
        .collect::<Vec<()>>()
        .await;

    progress.finish_with_message(format!("{} PDFs downloaded", *download_count.lock().await));

    println!("\nDone! PDFs saved to {}/", output_dir);

    Ok(())
}

async fn download_and_rename_pdf(
    client: &Client,
    url: &str,
    output_dir: &str,
    name_counts: &Arc<Mutex<HashMap<String, u32>>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Download PDF content
    let response = client.get(url).send().await?;
    if !response.status().is_success() {
        return Err(format!("HTTP error: {}", response.status()).into());
    }

    let bytes = response.bytes().await?;

    // Save to a temporary file first
    let temp_path = format!("{}/temp_{}.pdf", output_dir, uuid_simple());
    {
        let mut file = tokio::fs::File::create(&temp_path).await?;
        file.write_all(&bytes).await?;
        file.flush().await?;
    }

    // Extract title using pdftotext
    let title = extract_pdf_title(&temp_path).await?;

    // Sanitize the title for use as a filename
    let sanitized_title = sanitize_filename(&title);

    // Determine final filename with duplicate handling
    let final_path = {
        let mut counts = name_counts.lock().await;
        let count = counts.entry(sanitized_title.clone()).or_insert(0);
        let path = if *count == 0 {
            format!("{}/{}.pdf", output_dir, sanitized_title)
        } else {
            format!("{}/{} ({}).pdf", output_dir, sanitized_title, count)
        };
        *count += 1;
        path
    };

    // Rename temp file to final path
    tokio::fs::rename(&temp_path, &final_path).await?;

    Ok(())
}

async fn extract_pdf_title(pdf_path: &str) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let output = Command::new("pdftotext")
        .arg(pdf_path)
        .arg("-")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await?;

    if !output.status.success() {
        return Err("pdftotext failed".into());
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let first_line = text.lines().next().unwrap_or("Unknown").trim();

    if first_line.is_empty() {
        Ok("Unknown".to_string())
    } else {
        Ok(first_line.to_string())
    }
}

fn sanitize_filename(name: &str) -> String {
    let sanitized: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0' => '_',
            _ => c,
        })
        .collect();

    // Trim whitespace and dots from start/end
    let sanitized = sanitized.trim().trim_matches('.');

    if sanitized.is_empty() {
        "Unknown".to_string()
    } else {
        sanitized.to_string()
    }
}

fn uuid_simple() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let count = COUNTER.fetch_add(1, Ordering::SeqCst);
    format!(
        "{:x}{:x}{:x}",
        duration.as_secs(),
        duration.subsec_nanos(),
        count
    )
}