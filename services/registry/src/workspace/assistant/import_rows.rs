//! Why Master Data or Inventory rejected a row of an uploaded spreadsheet, in German. The
//! owners explain a row in English and name the template's columns (`sku: 1-32 letters…`);
//! an explanation not listed here is said as the owner wrote it. The UI's import pages say the
//! same (`import-row-errors.ts`).

fn column(name: &str) -> &str {
    match name {
        "sku" => "Artikelnummer",
        "code" => "Nummer",
        "name" => "Name",
        "contact" => "Ansprechpartner",
        "street" => "Straße",
        "postal_code" => "Postleitzahl",
        "city" => "Ort",
        "country" => "Land",
        "payment_days" => "Zahlungsziel",
        "currency" => "Währung",
        "language" => "Sprache",
        "sales_price" => "Verkaufspreis",
        "purchase_price" => "Einkaufspreis",
        "lead_time_days" => "Lieferzeit",
        "minimum_stock" => "Mindestbestand",
        "stock_unit" => "Lagereinheit",
        "vat_percent" => "Umsatzsteuer",
        "vat_id" => "USt-IdNr.",
        "tariff_number" => "Zolltarifnummer",
        "origin_country" => "Ursprungsland",
        "net_weight_kg" => "Nettogewicht in kg",
        "class" => "Klasse",
        "attributes" => "Merkmale",
        "tags" => "Tags",
        other => other,
    }
}

pub(super) fn german(error: &str) -> String {
    let between = |before: &str, after: &str| error.strip_prefix(before)?.strip_suffix(after);
    if let Some((key, row)) = error
        .strip_prefix("Repeats ")
        .and_then(|rest| rest.rsplit_once(" of row "))
    {
        return format!("wiederholt {key} aus Zeile {row}");
    }
    if let Some(code) = between("supplier_code: ", " is not a supplier of this company") {
        return format!("{code} ist kein Lieferant dieser Firma");
    }
    if let Some(sku) = between("", " is not a valid SKU") {
        return format!("{sku} ist keine gültige Artikelnummer");
    }
    if let Some((value, _)) = error
        .strip_prefix("The quantity ")
        .and_then(|rest| rest.split_once(" is not a whole number"))
    {
        return format!("Menge {value}: ganze Stück von 0 bis 1000000");
    }
    if let Some((_, missing)) = error
        .strip_prefix("Fill in all of ")
        .and_then(|rest| rest.rsplit_once("; missing "))
    {
        let missing: Vec<&str> = missing.split(", ").map(column).collect();
        return format!("es fehlt: {}", missing.join(", "));
    }
    if let Some((said, names)) = error
        .strip_prefix("class: ")
        .and_then(|rest| rest.split_once(" is not a class; there are: "))
    {
        return format!("Klasse {said} gibt es nicht; es gibt: {names}");
    }
    if let Some(names) =
        error.strip_prefix("class: name the class these attributes belong to; there are: ")
    {
        return format!("Klasse fehlt, zu der die Merkmale gehören; es gibt: {names}");
    }
    if error == "class: the Article already has another class, and that stays" {
        return "der Artikel hat schon eine andere Klasse, und die bleibt".to_owned();
    }
    if error.starts_with("class: there are no classes yet") {
        return "es gibt noch keine Klassen; leg in den Stammdaten unter Artikelklassen eine an (Recht „Klassifizierungen definieren“)"
            .to_owned();
    }
    if error == "class: you may not assign classes and attributes; leave these columns out" {
        return "Klasse und Merkmale darfst du nicht zuordnen; lass sie weg".to_owned();
    }
    if error == "tags: you may not tag articles; leave this column out" {
        return "Artikel darfst du nicht taggen; lass die Tags weg".to_owned();
    }
    if let Some((name, class, names)) = error.strip_prefix("attributes: ").and_then(|rest| {
        let (name, rest) = rest.split_once(" is not an attribute of ")?;
        let (class, names) = rest.split_once("; it has: ")?;
        Some((name, class, names))
    }) {
        return format!("{name} ist kein Merkmal von {class}; es gibt: {names}");
    }
    if let Some((value, name)) = error
        .strip_prefix("attributes: ")
        .and_then(|rest| rest.split_once(" does not fit "))
    {
        return format!("{value} passt nicht zu {name}");
    }
    if let Some((class, name)) = error
        .strip_prefix("attributes: ")
        .and_then(|rest| rest.split_once(" needs a value for "))
    {
        return format!("{class} braucht einen Wert für {name}");
    }
    if error.starts_with("purchase_price: you may not see") {
        return "Einkaufspreis: Du darfst Einkaufspreise nicht sehen oder ändern; lass die Spalte weg"
            .to_owned();
    }
    if let Some(unit) = between(
        "stock_unit: the article is counted in ",
        "; change its unit on the article",
    ) {
        return format!("Lagereinheit: Der Artikel zählt in {unit}; ändere die Einheit am Artikel");
    }
    if error.starts_with("stock_unit: you may not") {
        return "Lagereinheit darfst du nicht setzen; lass die Spalte weg".to_owned();
    }
    if let Some((name, _)) = error.split_once(": ") {
        let rule = match name {
            "sku" | "code" => "fehlt oder hat mehr als 32 Buchstaben, Ziffern oder Bindestriche",
            "name" => "fehlt oder ist länger als 120 Zeichen",
            "sales_price" | "purchase_price" => {
                "eine Zahl und die Währung in der Spalte currency; schreib 1250 oder 1250,00, „1.250“ ist nicht eindeutig"
            }
            "vat_percent" => "19, 7 oder 0 Prozent",
            "vat_id" => "Land und Nummer, etwa ATU12345678",
            "stock_unit" => "eine bekannte Einheit, etwa EA, M oder KG",
            "tariff_number" => "6 bis 11 Ziffern",
            "origin_country" => "zwei Buchstaben, etwa DE",
            "net_weight_kg" => "mehr als 0 und höchstens 1000000, auf das Gramm genau",
            "payment_days" | "lead_time_days" => "ganze Tage von 0 bis 365",
            "roles" => return "Rolle: customer, supplier oder both".to_owned(),
            "kind" => {
                return "Art: goods, machine, spare_part, bought_in_part oder service".to_owned();
            }
            "price_per and unit" => {
                return "Preis je Menge und Einheit bitte zusammen ausfüllen".to_owned();
            }
            "Address" => {
                return "Adresse: Straße, Postleitzahl und Ort bis 120 Zeichen, Land mit zwei Buchstaben (DE)"
                    .to_owned();
            }
            _ => return error.to_owned(),
        };
        return format!("{}: {rule}", column(name));
    }
    let said = if error.starts_with("Give supplier_code and lead_time_days together") {
        "Lieferantennummer und Lieferzeit bitte zusammen ausfüllen"
    } else if error.starts_with("contact up to 120 characters") {
        "Ansprechpartner bis 120 Zeichen, Währung mit drei Buchstaben (EUR), Sprache mit zwei (de)"
    } else if error.ends_with("changed meanwhile; import the file again") {
        "inzwischen geändert, bitte die Datei erneut importieren"
    } else if error.ends_with("registered meanwhile; import the file again") {
        "inzwischen angelegt, bitte die Datei erneut importieren"
    } else if error == "The preferred supplier is no longer a supplier" {
        "der bevorzugte Lieferant ist kein Lieferant mehr"
    } else if error.starts_with("Set the kind to import prices") {
        "für Preise, einen Lieferanten oder einen Mindestbestand bitte die Art ausfüllen"
    } else if error == "A supplier article number needs a preferred supplier" {
        "eine Artikelnummer des Lieferanten braucht einen bevorzugten Lieferanten"
    } else if error.starts_with("Master Data could not save")
        || error.starts_with("Master Data refused")
    {
        "konnte nicht gespeichert werden, bitte die Datei erneut importieren"
    } else if error == "The SKU is missing" {
        "Artikelnummer fehlt"
    } else if error == "The product revision is not valid" {
        "Materialrevision ist ungültig"
    } else if error == "A service has no stock" {
        "eine Dienstleistung hat keinen Bestand"
    } else if error == "The quantity is missing" {
        "Menge fehlt"
    } else if error.starts_with("The reason is longer than") {
        "Grund länger als 200 Zeichen"
    } else if error.starts_with("Reserved pieces held by warehouse work") {
        "Lagerarbeit hält reservierte Stück, die zurückgenommen werden müssten"
    } else if error.starts_with("The stock changed since the check") {
        "der Bestand hat sich seit der Prüfung geändert, bitte die Datei erneut prüfen"
    } else {
        error
    };
    said.to_owned()
}

#[cfg(test)]
mod tests {
    use super::german;

    #[test]
    fn row_errors_are_said_in_german() {
        for (owner, said) in [
            ("Repeats K-1 of row 2", "wiederholt K-1 aus Zeile 2"),
            (
                "supplier_code: L-9 is not a supplier of this company",
                "L-9 ist kein Lieferant dieser Firma",
            ),
            (
                "sales_price: a number with a currency",
                "Verkaufspreis: eine Zahl und die Währung in der Spalte currency; schreib 1250 oder 1250,00, „1.250“ ist nicht eindeutig",
            ),
            (
                "purchase_price: you may not see or change purchase prices; leave this column out",
                "Einkaufspreis: Du darfst Einkaufspreise nicht sehen oder ändern; lass die Spalte weg",
            ),
            ("The quantity is missing", "Menge fehlt"),
            (
                "The quantity 1.5 is not a whole number from 0 to 1000000",
                "Menge 1.5: ganze Stück von 0 bis 1000000",
            ),
            (
                "Fill in all of contact, street; missing street, city",
                "es fehlt: Straße, Ort",
            ),
            (
                "stock_unit: the article is counted in M; change its unit on the article",
                "Lagereinheit: Der Artikel zählt in M; ändere die Einheit am Artikel",
            ),
            ("Something new", "Something new"),
        ] {
            assert_eq!(german(owner), said);
        }
    }
}
