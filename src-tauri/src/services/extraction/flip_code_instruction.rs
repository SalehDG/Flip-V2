//! Parser for Flip transfer-funding instruction emails that carry the unique Flip code.
//! This template is distinct from ordinary transfer confirmation emails.

#[derive(Debug, Clone, PartialEq, Eq)] pub struct FlipCodeInstruction {
    pub code: Option<i64>,
    pub review_reason: Option<String>,
}

/// Returns Some only when the body matches the dedicated Flip funding-instruction template.
/// The code is the second "Jumlah Transfer" amount (funding to Flip) minus the first
/// "Jumlah Transfer" amount (recipient transfer). Ambiguous or invalid values are review-only.
pub fn parse_flip_code_instruction(body: &str) -> Option<FlipCodeInstruction> {
    let normalized = normalize_body(body).to_ascii_lowercase();
    let is_template = normalized.contains("informasi transaksi")
        && normalized.contains("id transaksi")
        && normalized.contains("bank tujuan")
        && normalized.contains("nomor rekening tujuan")
        && normalized.contains("jumlah transfer")
        && normalized.contains("atas nama")
        && normalized.contains("fliptech lentera ins");
    if !is_template { return None; }

    let amounts = extract_transfer_amounts(body);
    let (code, review_reason) = match amounts.as_slice() {
        [recipient_amount, flip_funding_amount] if *flip_funding_amount > *recipient_amount => {
            (Some(flip_funding_amount - recipient_amount), None)
        }
        [_, _] => (None, Some("Nominal transfer ke Flip tidak lebih besar dari nominal tujuan; Kode Flip tidak dapat dihitung.".to_string())),
        _ => (None, Some("Dua nominal Jumlah Transfer tidak berhasil diekstrak dengan jelas dari email instruksi Kode Flip.".to_string())),
    };
    Some(FlipCodeInstruction { code, review_reason })
}


fn extract_transfer_amounts(body: &str) -> Vec<i64> {
    let lines: Vec<&str> = body.lines().collect();
    let mut amounts = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if !trimmed.to_ascii_lowercase().starts_with("jumlah transfer") { continue; }
        let after_label = trimmed["jumlah transfer".len()..].trim().trim_start_matches([':', '-', ' ']);
        let mut amount = parse_amount(after_label);
        if amount.is_none() {
            for next in lines.iter().skip(index + 1).take(3) {
                let next = next.trim();
                if next.is_empty() { continue; }
                let lower = next.to_ascii_lowercase();
                if ["id transaksi", "tujuan", "bank tujuan", "nomor rekening", "atas nama", "transfer ke bank"]
                    .iter().any(|label| lower.starts_with(label)) { break; }
                amount = parse_amount(next);
                if amount.is_some() { break; }
            }
        }
        if let Some(value) = amount { amounts.push(value); }
    }
    amounts
}

fn parse_amount(text: &str) -> Option<i64> {
    let lower = text.to_ascii_lowercase();
    let start = lower.find("rp").map(|idx| idx + 2).unwrap_or(0);
    let tail = text.get(start..)?.trim_start();
    let numeric: String = tail.chars().take_while(|ch| ch.is_ascii_digit() || *ch == '.' || *ch == ',' || *ch == ' ').collect();
    let digits: String = numeric.chars().filter(char::is_ascii_digit).collect();
    let value = digits.parse::<i64>().ok()?;
    (value > 0).then_some(value)
}


fn normalize_body(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\u{00a0}', " ")
        .replace('\u{200b}', "")
        .replace('\u{feff}', "")
}


#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "INFORMASI TRANSAKSI\nID Transaksi\n#ST261130194507105PIQ5H\nTujuan\nMUHAMAD ABDUL KAROM\nBank Tujuan\nBCA\nNomor Rekening Tujuan\n5765526261\nJumlah Transfer\nRp 765.000\nJumlah Transfer\nRp 765.350\nTransfer ke Bank\nMandiri\nNomor Rekening\n1570006217393\nAtas Nama\nFLIPTECH LENTERA INS";

    #[test]
    fn calculates_flip_code_from_two_transfer_amounts() {
        assert_eq!(parse_flip_code_instruction(SAMPLE), Some(FlipCodeInstruction { code: Some(350), review_reason: None }));
    }

    #[test]
    fn recognizes_template_but_reviews_invalid_amounts() {
        let body = SAMPLE.replace("Rp 765.350", "Rp 764.900");
        assert_eq!(parse_flip_code_instruction(&body), Some(FlipCodeInstruction {
            code: None,
            review_reason: Some("Nominal transfer ke Flip tidak lebih besar dari nominal tujuan; Kode Flip tidak dapat dihitung.".to_string()),
        }));
    }

    #[test]
    fn ordinary_transfer_email_does_not_match_template() {
        let ordinary = "Informasi transaksi Nominal Rp10.000 Kode Unik Rp327 Biaya Admin Rp4.000";
        assert_eq!(parse_flip_code_instruction(ordinary), None);
    }
}
