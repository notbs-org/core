use super::*;

const ENGLISH: &str = "Order twenty new input sockets for the machine";
const GERMAN: &str = "Bestelle zwanzig neue Eingangssteckdosen für die Maschine.";

#[test]
fn bounded_text_preserves_exact_article_names_and_twenty_pieces() {
    let english = Intent::parse(ENGLISH).unwrap();
    let german = Intent::parse(GERMAN).unwrap();
    assert_eq!(english.pieces(), 20);
    assert_eq!(german.pieces(), 20);
    assert_eq!(
        english.article(),
        &ArticleLookup::ExactName("input sockets")
    );
    assert_eq!(
        german.article(),
        &ArticleLookup::ExactName("Eingangssteckdosen")
    );
    assert_eq!(
        Intent::parse("Order 20 new input sockets for the machine."),
        Ok(english)
    );
    assert_eq!(
        Intent::parse("Bestelle 20 neue Eingangssteckdosen für die Maschine"),
        Ok(german)
    );
    for text in [
        "Order +20 new input sockets for the machine",
        "Order 020 new input sockets for the machine",
        "Order 20.5 new input sockets for the machine",
        "Order 0 new input sockets for the machine",
        "Order 1000001 new input sockets for the machine",
        "Order 20 new input sockets for the machine and send it",
        "Order 20 new input sockets\nfor the machine",
    ] {
        assert!(Intent::parse(text).is_err(), "{text}");
    }
    assert!(Intent::parse(&format!("Order 20 new {} for the machine", "ä".repeat(121))).is_err());
    assert!(Intent::new(ArticleLookup::ExactSku("input sockets"), 20).is_err());
    assert!(Intent::new(ArticleLookup::ExactSku("INPUT-20"), 0).is_err());
}
