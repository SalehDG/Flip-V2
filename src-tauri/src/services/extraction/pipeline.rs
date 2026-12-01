//! Transaction extraction orchestration.
//! Database locks are held only for short SQL operations; OCR runs without the
//! database mutex so Gmail sync and other commands are not blocked by Tesseract.

use std::{fs::File, io::Read};

use base64::{engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD}, Engine};
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::Serialize;
use serde_json::Value;
use tauri::{AppHandle, Emitter};

use crate::{databases::Database, services::ocr::{run_tesseract, OcrExtractionStatus, TesseractOptions}};
use crate::services::extraction::email_parser::parse_flip_email;
use crate::services::extraction::flip_code_instruction::parse_flip_code_instruction;
use super::merge::auto_merge_complementary;


const MAX_AUTOMATIC_ATTEMPTS: i64 = 3;
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const JPEG_SIGNATURE: &[u8; 3] = b"\xFF\xD8\xFF";
const EXTRACTION_EVENT: &str = "flip://extraction-progress";
const EXTRACTION_SUMMARY_EVENT: &str = "flip://extraction-summary";



#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractionSummary {
    pub processed: usize,
    pub completed: usize,
    pub needs_review: usize,
    pub duplicate_review: usize,
    pub failed: usize,
    pub skipped: usize,
}


#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractionProgressEvent {
    pub transaction_id: i64,
    pub status: String,
    pub message: Option<String>,
}


#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractionTransactionRecord {
    pub id: i64,
    pub gmail_account_id: i64,
    pub account_email: String,
    pub gmail_message_id: String,
    pub flip_transaction_id: Option<String>,
    pub transaction_date: Option<String>,
    pub transaction_timestamp: Option<String>,
    pub recipient_name: Option<String>,
    pub amount: Option<i64>,
    pub transfer_note: Option<String>,
    pub ocr_raw_result: Option<String>,
    pub status: String,
    pub review_reason: Option<String>,
    pub last_error: Option<String>,
    pub png_path: Option<String>,
    pub attempt_count: i64,
    pub last_attempt_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub first_copied_at: Option<String>,
    pub last_copied_at: Option<String>,
}


#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractionStatusSummary {
    pub detected: i64,
    pub parsed: i64,
    pub ocr_processing: i64,
    pub completed: i64,
    pub needs_review: i64,
    pub duplicate_review: i64,
    pub failed: i64,
}


#[derive(Debug)]
struct PendingItem {
    id: i64,
    account_id: i64,
    message_id: String,
    subject: Option<String>,
    internal_date: Option<String>, // formatted from Gmail internalDate (milliseconds)
    payload_json: String,
}



/// Runs the automatic queue: Detected rows and Failed rows below the retry cap.
/// Needs Review is intentionally excluded from automatic retries to avoid repeatedly
/// OCR-ing deterministic/missing data. Manual retry is exposed separately.
pub fn run_pending_extraction(
    database: &Database,
    options: &TesseractOptions,
    app: Option<&AppHandle>,
) -> Result<ExtractionSummary, String> {
    let pending_ids = {
        let connection = database.connection.lock().map_err(lock_err)?;
        let mut statement = connection.prepare(
            "SELECT id FROM transactions
             WHERE (status='Detected' AND attempt_count < ?1)
                OR (status='Failed' AND attempt_count < ?1)
             ORDER BY id ASC",
        ).map_err(db_err)?;
        let rows = statement.query_map([MAX_AUTOMATIC_ATTEMPTS], |row| row.get::<_, i64>(0)).map_err(db_err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_err)?
    };

    let mut summary = ExtractionSummary::default();
    for id in pending_ids {
        match process_one(database, id, options, true, app) {
            Ok(Some(status)) => {
                summary.processed += 1;
                count_status(&mut summary, &status);
            }
            Ok(None) => summary.skipped += 1,
            Err(error) => {
                // Preserve the transaction and retry metadata; technical failures
                // are retried on later sync/startup only up to the automatic cap.
                set_terminal_state(database, id, "Failed", Some(&error), None, None, None, None, None, None)?;
                log_processing(database, id, "extraction", "Failed", Some(&error))?;
                emit_progress(app, id, "Failed", Some(&error));
                summary.processed += 1;
                summary.failed += 1;
            }
        }
    }
    if let Some(app) = app {
        let _ = app.emit(EXTRACTION_SUMMARY_EVENT, &summary);
    }
    Ok(summary)
}


/// Re-queues transactions interrupted while in Parsed or OCR Processing.
/// This is idempotent and should be run once during application startup.
pub fn recover_interrupted_extractions(database: &Database) -> Result<usize, String> {
    let connection = database.connection.lock().map_err(lock_err)?;
    let affected = connection.execute(
        "UPDATE transactions
         SET status='Detected',
             review_reason='Proses extraction sebelumnya terhenti. Transaksi dijadwalkan ulang.',
             last_error='Interrupted extraction recovered',
             updated_at=CURRENT_TIMESTAMP
         WHERE status IN ('Parsed','OCR Processing')",
        [],
    ).map_err(db_err)?;
    if affected > 0 {
        connection.execute(
            "INSERT INTO processing_logs (process_type, status, error_message)
             VALUES ('extraction-recovery', 'Recovered', ?1)",
            [format!("{} transaction(s) recovered from interrupted state", affected)],
        ).map_err(db_err)?;
    }
    Ok(affected)
}


/// Manually retries a single transaction regardless of the automatic retry cap.
pub fn retry_transaction_extraction(
    database: &Database,
    transaction_id: i64,
    options: &TesseractOptions,
    app: Option<&AppHandle>,
) -> Result<String, String> {
    {
        let connection = database.connection.lock().map_err(lock_err)?;
        let current_status: Option<String> = connection.query_row(
            "SELECT status FROM transactions WHERE id=?1", [transaction_id], |row| row.get(0),
        ).optional().map_err(db_err)?;
        let status = current_status.ok_or_else(|| format!("Transaction {transaction_id} tidak ditemukan."))?;
        if !matches!(status.as_str(), "Detected" | "Failed" | "Needs Review" | "Duplicate Review") {
            return Err(format!("Transaction tidak dapat di-retry dari status {status}."));
        }
    }
    match process_one(database, transaction_id, options, false, app) {
        Ok(Some(status)) => Ok(status),
        Ok(None) => Err(format!("Transaction {transaction_id} sedang diproses oleh worker lain.")),
        Err(error) => {
            set_terminal_state(database, transaction_id, "Failed", Some(&error), None, None, None, None, None, Some(&error))?;
            log_processing(database, transaction_id, "manual-retry", "Failed", Some(&error))?;
            emit_progress(app, transaction_id, "Failed", Some(&error));
            Err(error)
        }
    }
}

/// Stores a manual transfer-note correction and updates the transaction status.
/// The correction is committed together with its audit record.
pub fn correct_transfer_note(database: &Database, transaction_id: i64, new_note: &str) -> Result<String, String> {
    let cleaned = new_note.trim();
    if cleaned.is_empty() {
        return Err("Catatan Transfer tidak boleh kosong.".into());
    }

    let mut connection = database.connection.lock().map_err(lock_err)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
    let row: Option<(Option<String>, Option<String>, Option<String>, Option<i64>, String)> = transaction.query_row(
        "SELECT transfer_note, flip_transaction_id, transaction_date, amount, status
         FROM transactions WHERE id=?1",
        [transaction_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
    ).optional().map_err(db_err)?;
    let (old_note, flip_id, date, amount, current_status) = row.ok_or_else(|| format!("Transaction {transaction_id} tidak ditemukan."))?;
    if !matches!(current_status.as_str(), "Completed" | "Needs Review" | "Duplicate Review") {
        return Err(format!("Transfer Note tidak dapat dikoreksi saat status {current_status}."));
    }
    let recipient: Option<String> = transaction.query_row(
        "SELECT recipient_name FROM transactions WHERE id=?1", [transaction_id], |row| row.get(0),
    ).map_err(db_err)?;

    transaction.execute(
        "INSERT INTO correction_history (transaction_id, field_name, old_value, new_value)
         VALUES (?1, 'transfer_note', ?2, ?3)",
        params![transaction_id, old_note, cleaned],
    ).map_err(db_err)?;

    let duplicate = if let Some(id) = flip_id.as_deref() {
        transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM transactions WHERE flip_transaction_id=?1 AND id<>?2)",
            params![id, transaction_id], |row| row.get::<_, bool>(0),
        ).map_err(db_err)?
    } else { false };

    let missing_fields = flip_id.is_none() || date.is_none() || recipient.as_deref().unwrap_or_default().trim().is_empty() || amount.is_none();
    if duplicate {
        mark_existing_duplicate_rows(&transaction, flip_id.as_deref().unwrap_or_default(), transaction_id).map_err(db_err)?;
    }
    let (status, reason) = if duplicate {
        ("Duplicate Review", Some("Flip Transaction ID terdeteksi duplikat."))
    } else if missing_fields {
        ("Needs Review", Some("Field transaksi wajib belum lengkap; Catatan Transfer telah dikoreksi."))
    } else {
        ("Completed", None)
    };
    transaction.execute(
        "UPDATE transactions SET transfer_note=?1, status=?2, review_reason=?3,
            last_error=NULL, updated_at=CURRENT_TIMESTAMP WHERE id=?4",
        params![cleaned, status, reason, transaction_id],
    ).map_err(db_err)?;
    transaction.execute(
        "INSERT INTO processing_logs (transaction_id, process_type, status, error_message)
         VALUES (?1, 'manual-correction', ?2, ?3)",
        params![transaction_id, status, reason],
    ).map_err(db_err)?;
    transaction.commit().map_err(db_err)?;
    Ok(status.to_string())
}



#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessingLogRecord {
    pub id: i64,
    pub transaction_id: Option<i64>,
    pub account_email: Option<String>,
    pub process_type: String,
    pub status: String,
    pub error_message: Option<String>,
    pub created_at: String,
}


/// Applies a complete manual transaction correction and writes an audit entry for each changed field.
pub fn correct_transaction_fields(
    database: &Database,
    transaction_id: i64,
    transaction_date: &str,
    recipient_name: &str,
    flip_transaction_id: &str,
    amount: i64,
    transfer_note: &str,
) -> Result<String, String> {
    let date = transaction_date.trim();
    let recipient = recipient_name.trim();
    let flip_id = flip_transaction_id.trim();
    let note = transfer_note.trim();
    if amount <= 0 {
        return Err("Nominal harus lebih dari 0.".into());
    }
    let normalized_date = if date.is_empty() {
        None
    } else if date.contains('/') {
        let parts: Vec<_> = date.split('/').collect();
        if parts.len() == 3 && parts[0].len() == 2 && parts[1].len() == 2 && parts[2].len() == 4 {
            Some(format!("{}/{}/{}", parts[0], parts[1], parts[2]))
        } else { return Err("Format tanggal tidak valid. Gunakan YYYY-MM-DD.".into()); }
    } else if date.len() == 10 && date.chars().nth(4) == Some('-') {
        Some(format!("{}/{}/{}", &date[8..10], &date[5..7], &date[0..4]))
    } else { return Err("Format tanggal tidak valid. Gunakan YYYY-MM-DD.".into()); };

    let mut connection = database.connection.lock().map_err(lock_err)?;
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
    let old: Option<(Option<String>, Option<String>, Option<String>, Option<i64>, Option<String>, String)> = tx.query_row(
        "SELECT transaction_date, recipient_name, flip_transaction_id, amount, transfer_note, status FROM transactions WHERE id=?1",
        [transaction_id], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?))
    ).optional().map_err(db_err)?;
    let (old_date, old_recipient, old_flip, old_amount, old_note, current_status) = old.ok_or_else(|| format!("Transaksi {transaction_id} tidak ditemukan."))?;
    if !matches!(current_status.as_str(), "Completed" | "Needs Review" | "Duplicate Review" | "Failed") {
        return Err(format!("Transaksi tidak dapat dikoreksi dari status {current_status}."));
    }
    let values = [
        ("transaction_date", old_date.unwrap_or_default(), normalized_date.clone().unwrap_or_default()),
        ("recipient_name", old_recipient.unwrap_or_default(), recipient.to_string()),
        ("flip_transaction_id", old_flip.unwrap_or_default(), flip_id.to_string()),
        ("amount", old_amount.map(|v| v.to_string()).unwrap_or_default(), amount.to_string()),
        ("transfer_note", old_note.unwrap_or_default(), note.to_string()),
    ];
    for (field, old_value, new_value) in values.iter() {
        if old_value != new_value {
            tx.execute("INSERT INTO correction_history (transaction_id,field_name,old_value,new_value) VALUES (?1,?2,?3,?4)",
                params![transaction_id, field, old_value, new_value]).map_err(db_err)?;
        }
    }
    let duplicate: bool = if flip_id.is_empty() { false } else { tx.query_row("SELECT EXISTS(SELECT 1 FROM transactions WHERE flip_transaction_id=?1 AND id<>?2)", params![flip_id,transaction_id], |row| row.get(0)).map_err(db_err)? };
    let status = if duplicate { "Duplicate Review" } else { "Completed" };
    let reason = if duplicate { Some("Flip Transaction ID terdeteksi duplikat setelah koreksi." ) } else { None };
    tx.execute("UPDATE transactions SET transaction_date=?1,recipient_name=?2,flip_transaction_id=?3,amount=?4,transfer_note=?5,status=?6,review_reason=?7,last_error=NULL,updated_at=CURRENT_TIMESTAMP WHERE id=?8",
        params![normalized_date, recipient, flip_id, amount, note, status, reason, transaction_id]).map_err(db_err)?;
    tx.execute("INSERT INTO processing_logs (transaction_id,process_type,status,error_message) VALUES (?1,'manual-correction',?2,?3)", params![transaction_id,status,reason]).map_err(db_err)?;
    tx.commit().map_err(db_err)?;
    Ok(status.to_string())
}

pub fn list_processing_logs(database: &Database, limit: u32) -> Result<Vec<ProcessingLogRecord>, String> {
    let connection = database.connection.lock().map_err(lock_err)?;
    let mut statement = connection.prepare("SELECT l.id,l.transaction_id,a.email_address,l.process_type,l.status,l.error_message,l.created_at FROM processing_logs l LEFT JOIN transactions t ON t.id=l.transaction_id LEFT JOIN gmail_accounts a ON a.id=COALESCE(t.gmail_account_id,l.gmail_account_id) ORDER BY l.created_at DESC,l.id DESC LIMIT ?1").map_err(db_err)?;
    let rows = statement.query_map([i64::from(limit.clamp(1,500))], |row| Ok(ProcessingLogRecord { id:row.get(0)?, transaction_id:row.get(1)?, account_email:row.get(2)?, process_type:row.get(3)?, status:row.get(4)?, error_message:row.get(5)?, created_at:row.get(6)? })).map_err(db_err)?;
    rows.collect::<Result<Vec<_>,_>>().map_err(db_err)
}

pub fn list_extraction_transactions(
    database: &Database,
    limit: u32,
    offset: u32,
    status_filter: Option<&str>,
) -> Result<Vec<ExtractionTransactionRecord>, String> {
    let connection = database.connection.lock().map_err(lock_err)?;
    let limit = limit.clamp(1, 500);
    let offset = i64::from(offset);
    let mut statement = connection.prepare(
        "SELECT t.id, t.gmail_account_id, a.email_address, t.gmail_message_id,
                t.flip_transaction_id, t.transaction_date, t.transaction_timestamp, t.recipient_name, t.amount,
                t.transfer_note, t.ocr_raw_result, t.status, t.review_reason, t.last_error,
                t.png_path, t.attempt_count, t.last_attempt_at, t.created_at, t.updated_at,
                t.first_copied_at, t.last_copied_at
         FROM transactions t JOIN gmail_accounts a ON a.id=t.gmail_account_id
         WHERE t.merged_into_id IS NULL AND (?1 IS NULL OR t.status=?1)
         ORDER BY t.created_at DESC, t.id DESC LIMIT ?2 OFFSET ?3",
    ).map_err(db_err)?;
    let rows = statement.query_map(params![status_filter, i64::from(limit), offset], |row| Ok(ExtractionTransactionRecord {
        id: row.get(0)?, gmail_account_id: row.get(1)?, account_email: row.get(2)?, gmail_message_id: row.get(3)?,
        flip_transaction_id: row.get(4)?, transaction_date: row.get(5)?, transaction_timestamp: row.get(6)?, recipient_name: row.get(7)?, amount: row.get(8)?,
        transfer_note: row.get(9)?, ocr_raw_result: row.get(10)?, status: row.get(11)?, review_reason: row.get(12)?,
        last_error: row.get(13)?, png_path: row.get(14)?, attempt_count: row.get(15)?, last_attempt_at: row.get(16)?,
        created_at: row.get(17)?, updated_at: row.get(18)?,
        first_copied_at: row.get(19)?, last_copied_at: row.get(20)?,
    })).map_err(db_err)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
}


pub fn get_extraction_status_summary(database: &Database) -> Result<ExtractionStatusSummary, String> {
    let connection = database.connection.lock().map_err(lock_err)?;
    let mut statement = connection.prepare(
        "SELECT status, COUNT(*) FROM transactions WHERE merged_into_id IS NULL GROUP BY status",
    ).map_err(db_err)?;
    let mut summary = ExtractionStatusSummary { detected:0, parsed:0, ocr_processing:0, completed:0, needs_review:0, duplicate_review:0, failed:0 };
    let rows = statement.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))).map_err(db_err)?;
    for row in rows {
        let (status, count) = row.map_err(db_err)?;
        match status.as_str() {
            "Detected" => summary.detected = count,
            "Parsed" => summary.parsed = count,
            "OCR Processing" => summary.ocr_processing = count,
            "Completed" => summary.completed = count,
            "Needs Review" => summary.needs_review = count,
            "Duplicate Review" => summary.duplicate_review = count,
            "Failed" => summary.failed = count,
            _ => {}
        }
    }
    Ok(summary)
}


fn process_one(
    database: &Database,
    transaction_id: i64,
    options: &TesseractOptions,
    automatic: bool,
    app: Option<&AppHandle>,
) -> Result<Option<String>, String> {
    let item = claim_transaction(database, transaction_id, automatic)?;
    let Some(item) = item else { return Ok(None); };
    emit_progress(app, transaction_id, "Parsed", None);

    let payload: Value = match serde_json::from_str(&item.payload_json) {
        Ok(payload) => payload,
        Err(error) => {
            let reason = format!("Payload email tidak valid: {error}");
            let status = finish_review(database, &item, None, None, None, None, None, Some(&reason), None, app)?;
            return Ok(Some(status));
        }
    };
    let body = decoded_email_body(&payload);
    // Dedicated funding-instruction template must be classified before the generic
    // ST transfer-confirmation skip rule, because both share similar wording.
    if let Some(instruction) = parse_flip_code_instruction(&body) {
        create_flip_code_instruction_row(database, &item, instruction.code, instruction.review_reason.as_deref())?;
        let connection = database.connection.lock().map_err(lock_err)?;
        connection.execute("DELETE FROM processing_logs WHERE transaction_id=?1", params![item.id]).map_err(db_err)?;
        connection.execute("DELETE FROM transactions WHERE id=?1", params![item.id]).map_err(db_err)?;
        return Ok(Some(if instruction.code.is_some() { "Completed" } else { "Needs Review" }.to_string()));
    }
    if is_flip_transfer_confirmation_email(&body) {
        // ST confirmation emails only acknowledge a transfer request and instruct
        // the sender to fund Flip. They are not ledger transactions.
        let connection = database.connection.lock().map_err(lock_err)?;
        connection.execute("DELETE FROM processing_logs WHERE transaction_id=?1", params![item.id]).map_err(db_err)?;
        connection.execute("DELETE FROM transactions WHERE id=?1", params![item.id]).map_err(db_err)?;
        return Ok(Some("Skipped".to_string()));
    }
    if is_multi_destination_instruction_email(&body) {
        const REASON: &str = "Email instruksi transfer ke banyak tujuan, bukan bukti transaksi transfer selesai. Dilewati dari ekstraksi transaksi.";
        let connection = database.connection.lock().map_err(lock_err)?;
        // The transactions.status CHECK constraint does not include "Skipped" yet.
        // Keep the row in a valid terminal review state while recording the
        // classifier outcome separately in the processing log.
        connection.execute(
            "UPDATE transactions SET status='Needs Review', review_reason=?1, last_error=NULL, updated_at=CURRENT_TIMESTAMP WHERE id=?2",
            params![REASON, item.id],
        ).map_err(db_err)?;
        drop(connection);
        log_processing(database, item.id, "email-classifier", "Skipped", Some(REASON))?;
        emit_progress(app, item.id, "Needs Review", Some(REASON));
        return Ok(Some("Needs Review".to_string()));
    }
    let parsed = parse_flip_email(item.subject.as_deref(), &body);
    save_parsed_fields(database, item.id, &parsed)?;
    create_email_fee_component_rows(database, &item, &parsed)?;

    // CS-style emails without image attachments are ledgered using email fallback.
    // The Gmail internalDate is the authoritative date; recipient and note are intentionally blank.
    let attachments = local_png_attachments(database, item.account_id, &item.message_id)?;
    let is_cs_fallback = parsed.transaction_id.as_deref().is_some_and(|id| id.starts_with("CS"));
    if attachments.is_empty() && is_cs_fallback {
        let mut fallback = parsed.clone();
        fallback.transaction_date = item.internal_date.clone().or(fallback.transaction_date);
        fallback.recipient_name = None;
        fallback.email_transfer_note = None;
        fallback.review_reasons = vec!["Email fallback: penerima dan catatan transfer tidak tersedia. Nominal diambil dari email; mohon ditinjau.".to_string()];
        save_parsed_fields(database, item.id, &fallback)?;
        create_email_fee_component_rows(database, &item, &fallback)?;
        return finalize_email_only_with_image(database, &item, &fallback, "", "Email body fallback", "", app);
    }

    if !parsed.review_reasons.is_empty() {
        let reason = parsed.review_reasons.join(" ");
        let status = finish_review(database, &item, parsed.transaction_id.as_deref(), parsed.transaction_date.as_deref(), parsed.recipient_name.as_deref(), parsed.amount, None, Some(&reason), None, app)?;
        return Ok(Some(status));
    }

    if attachments.is_empty() {
        if let Some(note) = parsed.email_transfer_note.as_deref().filter(|note| !note.trim().is_empty()) {
            return finalize_email_only(database, &item, &parsed, note, app);
        }
        let reason = "Lampiran gambar invoice tidak ditemukan dan Catatan Transfer tidak tersedia di body email.";
        let status = finish_review(database, &item, parsed.transaction_id.as_deref(), parsed.transaction_date.as_deref(), parsed.recipient_name.as_deref(), parsed.amount, None, Some(reason), None, app)?;
        return Ok(Some(status));
    }
    if attachments.len() != 1 {
        let reason = "Lebih dari satu attachment gambar invoice ditemukan; perlu pemeriksaan manual.";
        let status = finish_review(database, &item, parsed.transaction_id.as_deref(), parsed.transaction_date.as_deref(), parsed.recipient_name.as_deref(), parsed.amount, None, Some(reason), None, app)?;
        return Ok(Some(status));
    }
    let image_path = &attachments[0];
    if let Err(error) = validate_image_file(image_path) {
        let reason = format!("Attachment gambar tidak valid atau tidak dapat dibaca: {error}");
        let status = finish_review(database, &item, parsed.transaction_id.as_deref(), parsed.transaction_date.as_deref(), parsed.recipient_name.as_deref(), parsed.amount, Some(image_path), Some(&reason), Some(&reason), app)?;
        return Ok(Some(status));
    }

    set_processing_status(database, transaction_id, "OCR Processing")?;
    emit_progress(app, transaction_id, "OCR Processing", None);
    let ocr = match run_tesseract(image_path, options) {
        Ok(result) => result,
        Err(error) => {
            if let Some(note) = parsed.email_transfer_note.as_deref().filter(|note| !note.trim().is_empty()) {
                let raw = format!("OCR error: {error}");
                return finalize_email_only_with_image(database, &item, &parsed, note, &raw, image_path, app);
            }
            let reason = format!("OCR gagal: {error}");
            let status = finish_review(database, &item, parsed.transaction_id.as_deref(), parsed.transaction_date.as_deref(), parsed.recipient_name.as_deref(), parsed.amount, Some(image_path), Some(&reason), Some(&reason), app)?;
            return Ok(Some(status));
        }
    };
    if ocr.status != OcrExtractionStatus::Completed || ocr.transfer_note.as_deref().unwrap_or_default().trim().is_empty() {
        if let Some(note) = parsed.email_transfer_note.as_deref().filter(|note| !note.trim().is_empty()) {
            return finalize_email_only_with_image(database, &item, &parsed, note, &ocr.raw_text, image_path, app);
        }
        let reason = ocr.review_reason.as_deref().unwrap_or("Catatan Transfer kosong atau tidak terbaca.");
        let status = finish_review(database, &item, parsed.transaction_id.as_deref(), parsed.transaction_date.as_deref(), parsed.recipient_name.as_deref(), parsed.amount, Some(image_path), Some(reason), None, app)?;
        persist_ocr_raw(database, transaction_id, &ocr.raw_text)?;
        return Ok(Some(status));
    }

    finalize_with_duplicate_check(database, &item, &parsed, &ocr.transfer_note, &ocr.raw_text, image_path, app)
}



/// Stores the calculated code from the special funding-instruction email as a
/// standalone, copyable component row. It uses the same synthetic-key convention
/// as Kode Flip/Admin rows created from ordinary transaction emails.
fn create_flip_code_instruction_row(
    database: &Database,
    item: &PendingItem,
    code: Option<i64>,
    review_reason: Option<&str>,
) -> Result<(), String> {
    let date = item.internal_date.as_deref();
    let is_completed = code.is_some() && date.is_some();
    let status = if is_completed { "Completed" } else { "Needs Review" };
    let reason = if is_completed { None } else {
        review_reason.or(Some("Kode Flip atau tanggal email tidak tersedia; perlu pemeriksaan manual."))
    };
    let synthetic_message_id = format!("{}::flip-component:Kode_Flip", item.message_id);
    let connection = database.connection.lock().map_err(lock_err)?;
    connection.execute(
        "INSERT OR IGNORE INTO transactions (
            gmail_account_id, gmail_message_id, flip_transaction_id, transaction_date, transaction_timestamp,
            recipient_name, amount, transfer_note, status, review_reason, png_path,
            created_at, updated_at
         ) VALUES (?1, ?2, NULL, ?3, NULL, NULL, ?4, 'Kode Flip', ?5, ?6, NULL,
            CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        params![item.account_id, synthetic_message_id, date, code, status, reason],
    ).map_err(db_err)?;
    connection.execute(
        "UPDATE transactions SET transaction_date=COALESCE(?1,transaction_date), amount=?2,
            transfer_note='Kode Flip', status=?3, review_reason=?4, last_error=NULL,
            updated_at=CURRENT_TIMESTAMP WHERE gmail_account_id=?5 AND gmail_message_id=?6",
        params![date, code, status, reason, item.account_id, synthetic_message_id],
    ).map_err(db_err)?;
    Ok(())
}


/// Creates separate copyable ledger rows for Flip's fee/code items.
/// Synthetic source keys keep the existing per-message uniqueness constraint while
/// making these rows non-retryable by the Gmail extraction worker.
fn create_email_fee_component_rows(
    database: &Database,
    item: &PendingItem,
    parsed: &crate::services::extraction::email_parser::EmailTransactionFields,
) -> Result<(), String> {
    let admin_net = parsed.admin_fee.unwrap_or(0).saturating_sub(parsed.discount.unwrap_or(0)).max(0);
    let mut components: Vec<(&str, i64)> = Vec::new();
    if let Some(code) = parsed.unique_code.filter(|value| *value > 0) { components.push(("Kode Flip", code)); }
    if admin_net > 0 { components.push(("Biaya Admin", admin_net)); }
    if components.is_empty() { return Ok(()); }

    let component_status = if parsed.transaction_date.is_some() { "Completed" } else { "Needs Review" };
    let component_review_reason = if parsed.transaction_date.is_some() { None } else { Some("Tanggal transaksi tidak ditemukan di email." ) };
    let connection = database.connection.lock().map_err(lock_err)?;
    for (kind, amount) in components {
        let synthetic_message_id = format!("{}::flip-component:{}", item.message_id, kind.replace(' ', "_"));
        connection.execute(
            "INSERT OR IGNORE INTO transactions (
                gmail_account_id, gmail_message_id, flip_transaction_id, transaction_date, transaction_timestamp,
                recipient_name, amount, transfer_note, status, review_reason, png_path,
                created_at, updated_at
             ) VALUES (?1, ?2, NULL, ?3, ?4, NULL, ?5, ?6, ?7, ?8, NULL,
                CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
            params![item.account_id, synthetic_message_id, parsed.transaction_date, parsed.transaction_timestamp, amount, kind, component_status, component_review_reason],
        ).map_err(db_err)?;
        // Keep generated component rows fresh on retry, without touching copy tracking.
        connection.execute(
            "UPDATE transactions SET transaction_date=COALESCE(?1,transaction_date), transaction_timestamp=COALESCE(?2,transaction_timestamp), amount=?3,
                transfer_note=?4, status=?5, review_reason=?6, last_error=NULL,
                updated_at=CURRENT_TIMESTAMP WHERE gmail_account_id=?7 AND gmail_message_id=?8",
            params![parsed.transaction_date, parsed.transaction_timestamp, amount, kind, component_status, component_review_reason, item.account_id, synthetic_message_id],
        ).map_err(db_err)?;
    }
    Ok(())
}


fn finalize_email_only(
    database: &Database, item: &PendingItem, parsed: &crate::services::extraction::email_parser::EmailTransactionFields,
    note: &str, app: Option<&AppHandle>,
) -> Result<Option<String>, String> {
    finalize_email_only_with_image(database, item, parsed, note, "Email body fallback", "", app)
}


fn finalize_email_only_with_image(
    database: &Database, item: &PendingItem, parsed: &crate::services::extraction::email_parser::EmailTransactionFields,
    note: &str, raw_text: &str, image_path: &str, app: Option<&AppHandle>,
) -> Result<Option<String>, String> {
    let status = if parsed.review_reasons.is_empty() { "Completed" } else { "Needs Review" };
    let reason = if status == "Completed" { None } else { Some(parsed.review_reasons.join(" ")) };
    let mut connection = database.connection.lock().map_err(lock_err)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
    transaction.execute(
        "UPDATE transactions SET flip_transaction_id=?1, transaction_date=?2, transaction_timestamp=COALESCE(?3,transaction_timestamp), recipient_name=?4,
            amount=?5, transfer_note=?6, ocr_raw_result=?7, png_path=NULLIF(?8,''), status=?9,
            review_reason=?10, last_error=NULL, updated_at=CURRENT_TIMESTAMP WHERE id=?11",
        params![parsed.transaction_id, parsed.transaction_date, parsed.transaction_timestamp, parsed.recipient_name, parsed.amount,
            note, raw_text, image_path, status, reason, item.id],
    ).map_err(db_err)?;
    transaction.execute(
        "INSERT INTO processing_logs (gmail_account_id, transaction_id, process_type, status, error_message)
         VALUES (?1, ?2, 'email-fallback', ?3, ?4)",
        params![item.account_id, item.id, status, reason],
    ).map_err(db_err)?;
    transaction.commit().map_err(db_err)?;
    emit_progress(app, item.id, status, reason.as_deref());
    Ok(Some(status.to_string()))
}


fn claim_transaction(database: &Database, id: i64, automatic: bool) -> Result<Option<PendingItem>, String> {
    let mut connection = database.connection.lock().map_err(lock_err)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
    let row: Option<(i64, String, Option<String>, Option<String>, String)> = transaction.query_row(
        "SELECT t.gmail_account_id, t.gmail_message_id, m.subject,
                strftime('%d/%m/%Y', CAST(m.internal_date AS INTEGER) / 1000, 'unixepoch'), m.payload_json
         FROM transactions t JOIN gmail_messages m
          ON m.gmail_account_id=t.gmail_account_id AND m.gmail_message_id=t.gmail_message_id
         WHERE t.id=?1 AND (
            (?2=1 AND ((t.status='Detected' AND t.attempt_count < ?3) OR (t.status='Failed' AND t.attempt_count < ?3)))
            OR (?2=0 AND t.status IN ('Detected','Failed','Needs Review','Duplicate Review'))
         )",
        params![id, automatic, MAX_AUTOMATIC_ATTEMPTS],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
    ).optional().map_err(db_err)?;
    let Some((account_id, message_id, subject, internal_date, payload_json)) = row else { transaction.commit().map_err(db_err)?; return Ok(None); };
    // Retrying must never erase previously extracted/corrected transaction data.
    // Keep fields intact while processing; successful extraction may replace them,
    // while partial/review results use COALESCE to retain existing values.
    transaction.execute(
        "UPDATE transactions SET transaction_timestamp=(
            SELECT strftime('%Y-%m-%dT%H:%M:%fZ', CAST(internal_date AS INTEGER) / 1000, 'unixepoch')
            FROM gmail_messages WHERE gmail_account_id=?1 AND gmail_message_id=?2
         ), updated_at=CURRENT_TIMESTAMP WHERE id=?3",
        params![account_id, message_id, id],
    ).map_err(db_err)?;
    transaction.execute(
        "UPDATE transactions SET status='Parsed',
            attempt_count=CASE WHEN ?1=1 THEN attempt_count+1 ELSE 0 END,
            last_attempt_at=CURRENT_TIMESTAMP, review_reason=NULL, last_error=NULL,
            updated_at=CURRENT_TIMESTAMP WHERE id=?2",
        params![automatic, id],
    ).map_err(db_err)?;
    transaction.execute(
        "INSERT INTO processing_logs (gmail_account_id, transaction_id, process_type, status)
         VALUES (?1, ?2, 'extraction', 'Started')",
        params![account_id, id],
    ).map_err(db_err)?;
    transaction.commit().map_err(db_err)?;
    Ok(Some(PendingItem { id, account_id, message_id, subject, internal_date, payload_json }))
}


fn save_parsed_fields(database: &Database, id: i64, parsed: &crate::services::extraction::email_parser::EmailTransactionFields) -> Result<(), String> {
    let connection = database.connection.lock().map_err(lock_err)?;
    // Partial re-extraction must not overwrite previously stored values with NULL.
    // Only newly parsed non-NULL fields replace the existing transaction fields.
    connection.execute(
        "UPDATE transactions SET flip_transaction_id=COALESCE(?1, flip_transaction_id),
            transaction_date=COALESCE(?2, transaction_date),
            transaction_timestamp=COALESCE(?3, transaction_timestamp),
            recipient_name=COALESCE(?4, recipient_name),
            amount=COALESCE(?5, amount), transfer_note=COALESCE(?6, transfer_note), updated_at=CURRENT_TIMESTAMP WHERE id=?7",
        params![parsed.transaction_id, parsed.transaction_date, parsed.transaction_timestamp, parsed.recipient_name, parsed.amount, parsed.email_transfer_note, id],
    ).map_err(db_err)?;
    Ok(())
}


fn validate_image_file(path: &str) -> Result<(), String> {
    let mut file = File::open(path).map_err(|error| error.to_string())?;
    let mut signature = [0u8; 8];
    let read = file.read(&mut signature).map_err(|error| error.to_string())?;
    if read >= PNG_SIGNATURE.len() && &signature == PNG_SIGNATURE {
        return Ok(());
    }
    if read >= JPEG_SIGNATURE.len() && &signature[..JPEG_SIGNATURE.len()] == JPEG_SIGNATURE {
        return Ok(());
    }
    Err("signature file bukan PNG atau JPEG yang valid".into())
}


fn local_png_attachments(database: &Database, account_id: i64, message_id: &str) -> Result<Vec<String>, String> {
    let connection = database.connection.lock().map_err(lock_err)?;
    let mut statement = connection.prepare(
        "SELECT local_path FROM gmail_attachments
         WHERE gmail_account_id=?1 AND gmail_message_id=?2
           AND detected_format IN ('png','jpeg')
         ORDER BY id ASC",
    ).map_err(db_err)?;
    let rows = statement.query_map(params![account_id, message_id], |row| row.get::<_, String>(0)).map_err(db_err)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(db_err)
}


fn set_processing_status(database: &Database, id: i64, status: &str) -> Result<(), String> {
    let connection = database.connection.lock().map_err(lock_err)?;
    connection.execute(
        "UPDATE transactions SET status=?1, updated_at=CURRENT_TIMESTAMP WHERE id=?2",
        params![status, id],
    ).map_err(db_err)?;
    Ok(())
}


fn finish_review(
    database: &Database,
    item: &PendingItem,
    flip_id: Option<&str>,
    date: Option<&str>,
    recipient: Option<&str>,
    amount: Option<i64>,
    png_path: Option<&str>,
    reason: Option<&str>,
    error: Option<&str>,
    app: Option<&AppHandle>,
) -> Result<String, String> {
    let mut connection = database.connection.lock().map_err(lock_err)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
    let duplicate = if let Some(id) = flip_id {
        transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM transactions WHERE flip_transaction_id=?1 AND id<>?2)",
            params![id, item.id],
            |row| row.get::<_, bool>(0),
        ).map_err(db_err)?
    } else {
        false
    };
    if duplicate {
        mark_existing_duplicate_rows(&transaction, flip_id.unwrap_or_default(), item.id).map_err(db_err)?;
    }
    let status = if duplicate { "Duplicate Review" } else { "Needs Review" };
    let final_reason = if duplicate {
        Some(match reason {
            Some(reason) if !reason.trim().is_empty() => format!("{reason} Flip Transaction ID terdeteksi pada Message lain."),
            _ => "Flip Transaction ID terdeteksi pada Message lain.".to_string(),
        })
    } else {
        reason.map(|value| value.to_string())
    };
    transaction.execute(
        "UPDATE transactions SET status=?1, review_reason=?2,
            flip_transaction_id=COALESCE(?3, flip_transaction_id),
            transaction_date=COALESCE(?4, transaction_date), recipient_name=COALESCE(?5, recipient_name),
            amount=COALESCE(?6, amount), png_path=COALESCE(?7, png_path), last_error=?8,
            updated_at=CURRENT_TIMESTAMP WHERE id=?9",
        params![status, final_reason, flip_id, date, recipient, amount, png_path, error, item.id],
    ).map_err(db_err)?;
    // Only auto-merge duplicate records when they complement each other without conflicts.
    if duplicate {
        let _ = auto_merge_complementary(&transaction, flip_id.unwrap_or_default())?;
    }
    transaction.execute(
        "INSERT INTO processing_logs (gmail_account_id, transaction_id, process_type, status, error_message)
         VALUES (?1, ?2, 'extraction', ?3, ?4)",
        params![item.account_id, item.id, status, final_reason],
    ).map_err(db_err)?;
    transaction.commit().map_err(db_err)?;
    emit_progress(app, item.id, status, final_reason.as_deref());
    Ok(status.to_string())
}

fn finalize_with_duplicate_check(
    database: &Database,
    item: &PendingItem,
    parsed: &crate::services::extraction::email_parser::EmailTransactionFields,
    transfer_note: &Option<String>,
    raw_text: &str,
    image_path: &str,
    app: Option<&AppHandle>,
) -> Result<Option<String>, String> {
    let mut connection = database.connection.lock().map_err(lock_err)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
    let duplicate: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM transactions WHERE flip_transaction_id=?1 AND id<>?2 AND flip_transaction_id IS NOT NULL)",
        params![parsed.transaction_id, item.id], |row| row.get(0),
    ).map_err(db_err)?;
    if duplicate {
        mark_existing_duplicate_rows(&transaction, parsed.transaction_id.as_deref().unwrap_or_default(), item.id).map_err(db_err)?;
    }
    let status = if duplicate { "Duplicate Review" } else { "Completed" };
    let reason = if duplicate { Some("Flip Transaction ID terdeteksi pada Message lain." ) } else { None };
    transaction.execute(
        "UPDATE transactions SET flip_transaction_id=?1, transaction_date=?2, transaction_timestamp=COALESCE(?3,transaction_timestamp), recipient_name=?4,
            amount=?5, transfer_note=?6, ocr_raw_result=?7, png_path=?8, status=?9,
            review_reason=?10, last_error=NULL, updated_at=CURRENT_TIMESTAMP WHERE id=?11",
        params![parsed.transaction_id, parsed.transaction_date, parsed.transaction_timestamp, parsed.recipient_name, parsed.amount, transfer_note, raw_text, image_path, status, reason, item.id],
    ).map_err(db_err)?;
    if duplicate {
        let _ = auto_merge_complementary(&transaction, parsed.transaction_id.as_deref().unwrap_or_default())?;
    }
    transaction.execute(
        "INSERT INTO processing_logs (gmail_account_id, transaction_id, process_type, status, error_message)
         VALUES (?1, ?2, 'extraction', ?3, ?4)",
        params![item.account_id, item.id, status, reason],
    ).map_err(db_err)?;
    transaction.commit().map_err(db_err)?;
    emit_progress(app, item.id, status, reason.as_deref());
    Ok(Some(status.to_string()))
}


fn persist_ocr_raw(database: &Database, id: i64, raw: &str) -> Result<(), String> {
    let connection = database.connection.lock().map_err(lock_err)?;
    connection.execute(
        "UPDATE transactions SET ocr_raw_result=?1, updated_at=CURRENT_TIMESTAMP WHERE id=?2",
        params![raw, id],
    ).map_err(db_err)?;
    Ok(())
}


fn mark_existing_duplicate_rows(
    transaction: &Transaction<'_>,
    flip_transaction_id: &str,
    current_id: i64,
) -> Result<(), rusqlite::Error> {
    const DUPLICATE_REASON: &str = "Flip Transaction ID terdeteksi pada Message lain.";
    let affected = transaction.execute(
        "UPDATE transactions SET status='Duplicate Review',
            review_reason=CASE
                WHEN review_reason IS NULL OR trim(review_reason)='' THEN ?3
                WHEN instr(review_reason, ?3)>0 THEN review_reason
                ELSE review_reason || ' ' || ?3
            END,
            updated_at=CURRENT_TIMESTAMP
         WHERE flip_transaction_id=?1 AND id<>?2",
        params![flip_transaction_id, current_id, DUPLICATE_REASON],
    )?;
    if affected > 0 {
        transaction.execute(
            "INSERT INTO processing_logs (gmail_account_id, transaction_id, process_type, status, error_message)
             SELECT gmail_account_id, id, 'duplicate-detection', 'Duplicate Review', ?3
             FROM transactions WHERE flip_transaction_id=?1 AND id<>?2",
            params![flip_transaction_id, current_id, DUPLICATE_REASON],
        )?;
    }
    Ok(())
}


fn set_terminal_state(
    database: &Database,
    id: i64,
    status: &str,
    reason: Option<&str>,
    flip_id: Option<&str>,
    date: Option<&str>,
    recipient: Option<&str>,
    amount: Option<i64>,
    png_path: Option<&str>,
    error: Option<&str>,
) -> Result<(), String> {
    let connection = database.connection.lock().map_err(lock_err)?;
    connection.execute(
        "UPDATE transactions SET status=?1, review_reason=?2,
            flip_transaction_id=COALESCE(?3, flip_transaction_id),
            transaction_date=COALESCE(?4, transaction_date), recipient_name=COALESCE(?5, recipient_name),
            amount=COALESCE(?6, amount), png_path=COALESCE(?7, png_path), last_error=?8,
            updated_at=CURRENT_TIMESTAMP WHERE id=?9",
        params![status, reason, flip_id, date, recipient, amount, png_path, error, id],
    ).map_err(db_err)?;
    Ok(())
}


fn log_processing(database: &Database, id: i64, process_type: &str, status: &str, error: Option<&str>) -> Result<(), String> {
    let connection = database.connection.lock().map_err(lock_err)?;
    connection.execute(
        "INSERT INTO processing_logs (transaction_id, process_type, status, error_message)
         VALUES (?1, ?2, ?3, ?4)",
        params![id, process_type, status, error],
    ).map_err(db_err)?;
    Ok(())
}


fn count_status(summary: &mut ExtractionSummary, status: &str) {
    match status {
        "Completed" => summary.completed += 1,
        "Needs Review" => summary.needs_review += 1,
        "Duplicate Review" => summary.duplicate_review += 1,
        "Failed" => summary.failed += 1,
        "Skipped" => summary.skipped += 1,
        _ => {}
    }
}


fn emit_progress(app: Option<&AppHandle>, transaction_id: i64, status: &str, message: Option<&str>) {
    if let Some(app) = app {
        let _ = app.emit(EXTRACTION_EVENT, ExtractionProgressEvent {
            transaction_id,
            status: status.to_string(),
            message: message.map(|value| value.to_string()),
        });
    }
}


/// Detect Flip ST confirmation emails that only acknowledge a transfer request.
/// These are intentionally excluded from the transaction list entirely.
fn is_flip_transfer_confirmation_email(body: &str) -> bool {
    let normalized = body.to_ascii_lowercase();
    normalized.contains("kamu baru aja ngajuin transaksi kirim uang via flip")
        && normalized.contains("supaya transaksinya bisa diproses")
        && normalized.contains("transfer ke rekening flip")
        && normalized.contains("atas nama")
        && normalized.contains("fliptech lentera ins")
}


/// Detect Flip multi-destination transfer instruction emails, which are not
/// completed transfer receipts and should not enter OCR/extraction.
fn is_multi_destination_instruction_email(body: &str) -> bool {
    // Detailed Flip payment instructions are intentionally ledgered: the email
    // contains Nominal, Kode Unik, Admin Fee and a transfer total.
    if crate::services::extraction::email_parser::is_flip_fee_payment_template(body) { return false; }
    let normalized = body.to_ascii_lowercase();
    let has_multi_destination_phrase = normalized.contains("transaksi ke banyak tujuan")
        || normalized.contains("buat transaksi ke banyak tujuan")
        || normalized.contains("jumlah tujuan");
    let has_instruction_context = normalized.contains("agar transaksinya bisa kami proses")
        || normalized.contains("transfer ke bank")
        || normalized.contains("jumlah transfer");
    has_multi_destination_phrase && has_instruction_context
}


fn decode_base64url(value: &str) -> Result<Vec<u8>, String> {
    URL_SAFE_NO_PAD.decode(value).or_else(|_| URL_SAFE.decode(value)).map_err(|error| error.to_string())
}


pub(crate) fn decoded_email_body(message: &Value) -> String {
    // Gmail API message bodies are nested under Message.payload. Some tests or
    // diagnostic callers pass the MIME payload directly, so support both shapes.
    let mime_root = message.get("payload").unwrap_or(message);
    let mut plain = Vec::new();
    let mut html = Vec::new();
    collect_body_parts(mime_root, &mut plain, &mut html);
    if !plain.is_empty() { plain.join("\n") } else { html.join("\n") }
}


fn collect_body_parts(value: &Value, plain: &mut Vec<String>, html: &mut Vec<String>) {
    let mime = value.get("mimeType").and_then(Value::as_str).unwrap_or_default();
    // Gmail often includes `attachmentId: null` on ordinary MIME body parts.
    // Presence alone must not classify the part as an attachment.
    let has_filename = value
        .get("filename")
        .and_then(Value::as_str)
        .is_some_and(|name| !name.trim().is_empty());
    let has_attachment_id = value
        .pointer("/body/attachmentId")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.trim().is_empty());
    let is_attachment = has_filename || has_attachment_id;
    if is_attachment {
        return;
    }

    if let Some(data) = value.pointer("/body/data").and_then(Value::as_str) {
        if let Ok(bytes) = decode_base64url(data) {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            if mime.eq_ignore_ascii_case("text/plain") {
                if !text.trim().is_empty() { plain.push(text); }
            } else if mime.eq_ignore_ascii_case("text/html") {
                if !text.trim().is_empty() { html.push(html_to_text(&text)); }
            }
        }
    }
    if let Some(parts) = value.get("parts").and_then(Value::as_array) {
        for part in parts { collect_body_parts(part, plain, html); }
    }
}

/// Lightweight HTML-to-text conversion for invoice email bodies; avoids adding a
/// parser dependency to the desktop bundle. Scripts/styles are discarded.
fn html_to_text(html: &str) -> String {
    let mut output = String::with_capacity(html.len());
    let mut in_tag = false;
    let mut tag_name = String::new();
    let mut skip_block: Option<String> = None;
    for ch in html.chars() {
        if ch == '<' {
            in_tag = true;
            tag_name.clear();
            continue;
        }
        if in_tag {
            if ch == '>' {
                in_tag = false;
                let trimmed = tag_name.trim().trim_end_matches('/').to_ascii_lowercase();
                if trimmed.starts_with("script") { skip_block = Some("script".into()); }
                if trimmed.starts_with("style") { skip_block = Some("style".into()); }
                if trimmed.starts_with("/script") || trimmed.starts_with("/style") { skip_block = None; }
                if ["br", "p", "/p", "div", "/div", "li", "/li", "tr", "/tr", "/td", "/table", "/h1", "/h2", "/h3"].contains(&trimmed.as_str()) {
                    output.push('\n');
                }
            } else if tag_name.len() < 40 { tag_name.push(ch); }
            continue;
        }
        if skip_block.is_none() { output.push(ch); }
    }
    decode_html_entities(&output).replace('\u{00a0}', " ").trim().to_string()
}


fn decode_html_entities(text: &str) -> String {
    text.replace("&nbsp;", " ").replace("&#160;", " ").replace("&amp;", "&")
        .replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"")
        .replace("&#39;", "'").replace("&apos;", "'")
}


fn lock_err(error: impl std::fmt::Display) -> String {
    format!("Database lock failed: {error}")
}
fn db_err(error: rusqlite::Error) -> String { format!("Database error: {error}") }


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flip_instruction_email_creates_standalone_code_flip_row() {
        let (database, path) = create_test_database();
        let item = PendingItem { id: 1, account_id: 1, message_id: "instruction-message".to_string(), subject: None, internal_date: Some("30/11/2026".to_string()), payload_json: "{}".to_string() };
        let body = "INFORMASI TRANSAKSI\nID Transaksi\n#ST261130194507105PIQ5H\nTujuan\nMUHAMAD ABDUL KAROM\nBank Tujuan\nBCA\nNomor Rekening Tujuan\n5765526261\nJumlah Transfer\nRp 765.000\nJumlah Transfer\nRp 765.350\nTransfer ke Bank\nMandiri\nNomor Rekening\n1570006217393\nAtas Nama\nFLIPTECH LENTERA INS";
        let instruction = parse_flip_code_instruction(body).unwrap();
        create_flip_code_instruction_row(&database, &item, instruction.code, instruction.review_reason.as_deref()).unwrap();
        let connection = database.connection.lock().unwrap();
        let row: (String, i64, String, String) = connection.query_row("SELECT transfer_note, amount, status, gmail_message_id FROM transactions WHERE gmail_message_id LIKE 'instruction-message::flip-component:%'", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))).unwrap();
        assert_eq!(row, ("Kode Flip".to_string(), 350, "Completed".to_string(), "instruction-message::flip-component:Kode_Flip".to_string()));
        drop(connection);
        remove_test_database(database, &path);
    }

    #[test]
    fn fee_components_create_code_and_admin_rows_when_admin_is_not_discounted() {
        let (database, path) = create_test_database();
        let item = PendingItem { id: 1, account_id: 1, message_id: "message-1".to_string(), subject: None, internal_date: Some("23/11/2026".to_string()), payload_json: "{}".to_string() };
        let parsed = crate::services::extraction::email_parser::parse_flip_email(None, "Informasi Transaksi\nID Transaksi\n#CS261123103326704Y5ULUO\nWaktu Terkirim\n23 November 2026 13:30 WIB\nNama Tujuan\nFLIPTECH LENTERA INS\nNominal\nRp2.159.200\nBiaya Admin\nRp4.000\nKode Unik\nRp325\nJumlah Transfer\nRp2.163.525");
        create_email_fee_component_rows(&database, &item, &parsed).unwrap();
        let connection = database.connection.lock().unwrap();
        let rows: Vec<(String, i64, String)> = connection.prepare("SELECT transfer_note,amount,status FROM transactions WHERE gmail_message_id LIKE 'message-1::flip-component:%' ORDER BY id").unwrap().query_map([], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?))).unwrap().collect::<Result<_,_>>().unwrap();
        assert_eq!(rows, vec![("Kode Flip".to_string(),325,"Completed".to_string()),("Biaya Admin".to_string(),4000,"Completed".to_string())]);
        drop(connection);
        remove_test_database(database, &path);
    }


    #[test]
    fn fee_component_discount_removes_admin_row_but_keeps_unique_code() {
        let (database, path) = create_test_database();
        let item = PendingItem { id: 1, account_id: 1, message_id: "message-1".to_string(), subject: None, internal_date: Some("23/11/2026".to_string()), payload_json: "{}".to_string() };
        let parsed = crate::services::extraction::email_parser::parse_flip_email(None, "Informasi Transaksi\nID Transaksi\n#CS261123103326704Y5ULUO\nWaktu Terkirim\n23 November 2026 13:30 WIB\nNama Tujuan\nFLIPTECH LENTERA INS\nNominal\nRp2.159.200\nBiaya Admin\nRp4.000\nKode Unik\nRp325\nDiskon\n--Rp4.000\nJumlah Transfer\nRp2.159.525");
        create_email_fee_component_rows(&database, &item, &parsed).unwrap();
        let connection = database.connection.lock().unwrap();
        let rows: Vec<(String, i64)> = connection.prepare("SELECT transfer_note,amount FROM transactions WHERE gmail_message_id LIKE 'message-1::flip-component:%' ORDER BY id").unwrap().query_map([], |row| Ok((row.get(0)?,row.get(1)?))).unwrap().collect::<Result<_,_>>().unwrap();
        assert_eq!(rows, vec![("Kode Flip".to_string(),325)]);
        drop(connection);
        remove_test_database(database, &path);
    }


    #[test]
    fn detects_st_confirmation_email_to_skip_entirely() {
        let body = "Kamu baru aja ngajuin transaksi kirim uang via Flip. Supaya transaksinya bisa diproses, yuk transfer ke rekening Flip. Atas Nama FLIPTECH LENTERA INS.";
        assert!(is_flip_transfer_confirmation_email(body));
        assert!(!is_flip_transfer_confirmation_email("Informasi transaksi Nominal Rp10.000 Kode Unik Rp327 Biaya Admin Rp4.000"));
    }

    #[test]
    fn detects_multi_destination_transfer_instruction_email() {
        let body = "Kamu baru aja buat transaksi ke banyak tujuan via Flip.\nJumlah Tujuan\n2\nAgar transaksinya bisa kami proses, silakan transfer ke rekening Flip.\nJumlah Transfer\nRp5.388.825";
        assert!(is_multi_destination_instruction_email(body));
    }

    #[test]
    fn detailed_flip_fee_instruction_email_is_not_skipped() {
        let body = "Informasi Transaksi\nID Transaksi\n#CS261123103326704Y5ULUO\nJumlah Tujuan\n2\nNominal\nRp2.159.200\nBiaya Admin\nRp4.000\nKode Unik\nRp325\nDiskon\n--Rp4.000\nJumlah Transfer\nRp2.159.525\nAtas Nama\nFLIPTECH LENTERA INS";
        assert!(!is_multi_destination_instruction_email(body));
    }


    #[test]
    fn does_not_skip_single_recipient_transfer_receipt() {
        let body = "ID Transaksi\n#ST123456789\nNama Tujuan\nEDDY KURNIAWAN\nJumlah Transfer\nRp856.000";
        assert!(!is_multi_destination_instruction_email(body));
    }

    #[test]
    fn html_conversion_removes_tags_and_script_content() {
        assert_eq!(html_to_text("<p>Hello &amp; World</p><script>alert(1)</script>"), "Hello & World");
    }

    #[test]
    fn decodes_nested_plain_text_and_prefers_plain_text() {
        let payload = serde_json::json!({"mimeType":"multipart/mixed","parts":[
            {"mimeType":"text/html","body":{"data":"PHA-SGVsbG8gQm9keTwvcD4="}},
            {"mimeType":"multipart/alternative","parts":[{"mimeType":"text/plain","body":{"data":"dGVzdCBwbGFpbg=="}}]}
        ]});
        assert_eq!(decoded_email_body(&payload), "test plain");
    }

    #[test]
    fn ignores_text_attachment_parts_when_parsing_email_body() {
        let payload = serde_json::json!({"mimeType":"multipart/mixed","parts":[
            {"mimeType":"text/plain","body":{"data":"Ym9keSB0ZXh0"}},
            {"mimeType":"text/plain","filename":"attached.txt","body":{"data":"YXR0YWNobWVudCB0ZXh0"}}
        ]});
        assert_eq!(decoded_email_body(&payload), "body text");
    }

    #[test]
    fn decodes_gmail_message_with_payload_wrapper_and_null_attachment_id() {
        let message = serde_json::json!({
            "id": "message-id",
            "payload": {
                "mimeType": "multipart/alternative",
                "parts": [
                    {"mimeType": "text/plain", "body": {"attachmentId": null, "data": "SGVsbG8gZGFyaQ=="}},
                    {"mimeType": "text/html", "body": {"attachmentId": null, "data": "PHA-SGVsbG88L3A-"}}
                ]
            }
        });
        assert_eq!(decoded_email_body(&message), "Hello dari");
    }


    #[test]
    fn uses_html_only_when_plain_text_missing() {

        let payload = serde_json::json!({"mimeType":"text/html","body":{"data":"PHA-SGVsbG88L3A-"}});
        assert!(decoded_email_body(&payload).contains("Hello"));
    }

    fn create_test_database() -> (Database, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("flip-extraction-test-{}.sqlite", uuid::Uuid::new_v4()));
        let database = Database::new(&path).unwrap();
        {
            let connection = database.connection.lock().unwrap();
            connection.execute("INSERT INTO gmail_accounts(email_address) VALUES ('pipeline-test@gmail.com')", []).unwrap();
            connection.execute(
                "INSERT INTO gmail_messages(gmail_account_id,gmail_message_id,gmail_thread_id,payload_json) VALUES (1,'message-1','thread-1','{}')",
                [],
            ).unwrap();
            connection.execute(
                "INSERT INTO transactions(gmail_account_id,gmail_message_id,status) VALUES (1,'message-1','Detected')",
                [],
            ).unwrap();
        }
        (database, path)
    }


    fn remove_test_database(database: Database, path: &std::path::Path) {
        drop(database);
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }


    #[test]
    fn manual_retry_preserves_existing_extracted_fields_and_resets_retry_budget() {
        let (database, path) = create_test_database();
        {
            let connection = database.connection.lock().unwrap();
            connection.execute(
                "UPDATE transactions SET status='Needs Review',flip_transaction_id='ST12345678',
                 transaction_date='01/01/2026',recipient_name='Old Name',amount=5000,
                 transfer_note='Old Note',ocr_raw_result='Old OCR',png_path='old.png',attempt_count=3 WHERE id=1",
                [],
            ).unwrap();
        }
        assert!(claim_transaction(&database, 1, false).unwrap().is_some());
        {
            let connection = database.connection.lock().unwrap();
            let state: (String, i64, Option<String>, Option<String>, Option<String>, Option<i64>, Option<String>, Option<String>) = connection.query_row(
                "SELECT status,attempt_count,flip_transaction_id,transaction_date,recipient_name,amount,transfer_note,ocr_raw_result FROM transactions WHERE id=1",
                [],
                |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?,row.get(6)?,row.get(7)?)),
            ).unwrap();
            assert_eq!(state, (
                "Parsed".into(), 0, Some("ST12345678".into()), Some("01/01/2026".into()),
                Some("Old Name".into()), Some(5000), Some("Old Note".into()), Some("Old OCR".into())
            ));
            let png_path: Option<String> = connection.query_row("SELECT png_path FROM transactions WHERE id=1", [], |row| row.get(0)).unwrap();
            assert_eq!(png_path, Some("old.png".into()));
        }
        remove_test_database(database, &path);
    }


    #[test]
    fn partial_parse_does_not_clear_existing_transaction_fields() {
        let (database, path) = create_test_database();
        {
            let connection = database.connection.lock().unwrap();
            connection.execute(
                "UPDATE transactions SET flip_transaction_id='ST12345678',
                 transaction_date='01/01/2026',recipient_name='Old Name',amount=5000 WHERE id=1",
                [],
            ).unwrap();
        }
        let partial = crate::services::extraction::email_parser::EmailTransactionFields {
            transaction_id: None,
            transaction_date: Some("02/01/2026".to_string()),
            transaction_timestamp: None,
            recipient_name: None,
            amount: None,
            admin_fee: None,
            unique_code: None,
            discount: None,
            email_transfer_note: None,
            review_reasons: vec!["partial parse".to_string()],
        };
        save_parsed_fields(&database, 1, &partial).unwrap();
        {
            let connection = database.connection.lock().unwrap();
            let fields: (Option<String>, Option<String>, Option<String>, Option<i64>) = connection.query_row(
                "SELECT flip_transaction_id,transaction_date,recipient_name,amount FROM transactions WHERE id=1",
                [],
                |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
            ).unwrap();
            assert_eq!(fields, (
                Some("ST12345678".into()), Some("02/01/2026".into()),
                Some("Old Name".into()), Some(5000),
            ));
        }
        remove_test_database(database, &path);
    }


    #[test]
    fn automatic_claim_increments_and_obeys_retry_cap() {
        let (database, path) = create_test_database();
        {
            let connection = database.connection.lock().unwrap();
            connection.execute("UPDATE transactions SET status='Failed',attempt_count=2 WHERE id=1", []).unwrap();
        }
        assert!(claim_transaction(&database, 1, true).unwrap().is_some());
        {
            let connection = database.connection.lock().unwrap();
            connection.execute("UPDATE transactions SET status='Failed' WHERE id=1", []).unwrap();
            let count: i64 = connection.query_row("SELECT attempt_count FROM transactions WHERE id=1", [], |row| row.get(0)).unwrap();
            assert_eq!(count, 3);
        }
        assert!(claim_transaction(&database, 1, true).unwrap().is_none());
        remove_test_database(database, &path);
    }


    #[test]
    fn startup_recovery_requeues_interrupted_states() {
        let (database, path) = create_test_database();
        {
            let connection = database.connection.lock().unwrap();
            connection.execute("UPDATE transactions SET status='OCR Processing' WHERE id=1", []).unwrap();
        }
        assert_eq!(recover_interrupted_extractions(&database).unwrap(), 1);
        {
            let connection = database.connection.lock().unwrap();
            let status: String = connection.query_row("SELECT status FROM transactions WHERE id=1", [], |row| row.get(0)).unwrap();
            assert_eq!(status, "Detected");
        }
        remove_test_database(database, &path);
    }
}


/// Marks eligible transactions as copied only after the frontend confirms clipboard write.
/// The first-copy timestamp is immutable; subsequent copies update only last_copied_at.
pub fn mark_transactions_copied(database: &Database, transaction_ids: &[i64]) -> Result<usize, String> {
    if transaction_ids.is_empty() { return Ok(0); }
    let mut connection = database.connection.lock().map_err(lock_err)?;
    let transaction = connection.transaction().map_err(db_err)?;
    let mut updated = 0usize;
    for id in transaction_ids.iter().copied().filter(|id| *id > 0) {
        updated += transaction.execute(
            "UPDATE transactions SET first_copied_at=COALESCE(first_copied_at, strftime('%Y-%m-%d %H:%M:%f','now')), last_copied_at=strftime('%Y-%m-%d %H:%M:%f','now'), retention_until=datetime('now', '+' || COALESCE((SELECT CAST(setting_value AS INTEGER) FROM app_settings WHERE setting_key='retention_period'), 7) || ' days'), updated_at=datetime('now') WHERE id=?1 AND status IN ('Completed','Needs Review')",
            params![id],
        ).map_err(db_err)?;
    }
    transaction.commit().map_err(db_err)?;
    Ok(updated)
}
