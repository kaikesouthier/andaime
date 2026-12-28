FAULT = "@FAULT@"
WORTH = {"I": 1, "V": 5, "X": 10, "L": 50, "C": 100, "D": 500, "M": 1000}


def to_number(text):
    if FAULT == "always-ten":
        return 10
    if not text or set(text) - set(WORTH):
        if FAULT == "takes-anything":
            return 0
        raise ValueError("no number")
    total = 0
    for this, after in zip(text, text[1:] + " "):
        down = WORTH[this] < WORTH.get(after, 0) and FAULT != "only-adds"
        total += -WORTH[this] if down else WORTH[this]
    return total
