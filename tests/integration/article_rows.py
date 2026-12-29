"""Raw Master Data article rows for fixtures that seed the database directly.

Master Data writes the search keys with every article and completes them only when it starts. Rows a
fixture inserts directly carry the same keys, built as `article_search::index_keys` builds them.
"""
import unicodedata

MIN_PREFIX = 2
MIN_INSIDE = 3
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


def _term_keys(term):
    keys = {f"t:{term}"} | {f"p:{term[:end]}" for end in range(MIN_PREFIX, len(term))}
    keys |= {f"s:{term[start:]}" for start in range(1, len(term) - MIN_INSIDE + 1)}
    return keys | _deletions(term)


def name_keys(name):
    """The keys Master Data derives from an article name alone."""
    terms = _terms(name)
    keys = {f"b:{name}", f"e:{' '.join(terms)}"}
    for term in terms:
        keys |= _term_keys(term)
    return keys


def sku_keys(sku):
    """The keys Master Data derives from an article number alone."""
    return {f"b:{sku}", f"e:{sku.lower()}"} | _term_keys(sku.lower())


def search_keys(sku, name):
    return sorted(name_keys(name) | sku_keys(sku))


# The same sku_keys for mongosh fixtures that clone rows in bulk (ASCII SKUs).
SKU_KEYS_JS = """
const skuKeys = (sku) => {
    const term = sku.toLowerCase();
    const keys = [`b:${sku}`, `e:${term}`, `t:${term}`];
    for (let end = %d; end < term.length; end++) keys.push(`p:${term.slice(0, end)}`);
    for (let start = 1; start <= term.length - %d; start++) keys.push(`s:${term.slice(start)}`);
    if (term.length >= %d && term.length <= %d && /[a-z]/.test(term)) {
        keys.push(`d:${term}`);
        for (let i = 0; i < term.length; i++) keys.push(`d:${term.slice(0, i)}${term.slice(i + 1)}`);
    }
    return keys;
};
""" % (MIN_PREFIX, MIN_INSIDE, FUZZY_LENGTH.start, FUZZY_LENGTH.stop - 1)


def with_search_keys(row):
    """The row with the search keys Master Data would have written for its SKU and name."""
    return row | {"search_keys_v1": search_keys(row["sku"], row["name"])}
