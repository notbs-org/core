"""Raw Master Data article rows for fixtures that seed the database directly.

Master Data writes the search keys with every article; it does not fill them in later. Rows a
fixture inserts directly carry the same keys, built as `article_search::index_keys` builds them.
"""
import unicodedata

MIN_PREFIX = 2
FUZZY_LENGTH = range(4, 33)


def _terms(name):
    normalized = unicodedata.normalize("NFC", name.lower().replace("ß", "ss"))
    terms, current = [], ""
    for char in normalized:
        if char.isalnum():
            current += char
        elif current:
            terms.append(current)
            current = ""
    return terms + ([current] if current else [])


def _deletions(term):
    if len(term) not in FUZZY_LENGTH or not any(char.isalpha() for char in term):
        return set()
    return {f"d:{term}"} | {f"d:{term[:i] + term[i + 1:]}" for i in range(len(term))}


def search_keys(sku, name):
    sku_normalized = sku.lower()
    terms = _terms(name)
    keys = {f"b:{sku}", f"b:{name}", f"e:{sku_normalized}", f"e:{' '.join(terms)}"}
    for term in [*terms, sku_normalized]:
        keys.add(f"t:{term}")
        keys.update(f"p:{term[:end]}" for end in range(MIN_PREFIX, len(term)))
        keys.update(_deletions(term))
    return sorted(keys)


def with_search_keys(row):
    """The row with the search keys Master Data would have written for its SKU and name."""
    return row | {"search_keys_v1": search_keys(row["sku"], row["name"])}
