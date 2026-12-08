"""Which prompts capture-prompt.sh stores, and what text it stores.

Only an explicit request is captured: the prompt must start with
"remember:" (any case). The text after the prefix is stored. Phrase
triggers ("i like", "dont forget", ...) matched anywhere in a prompt
stored session chatter such as "I like the plan" as lasting insights,
so they are gone.
"""
import re

PREFIX = "remember:"
MIN_CHARS, MAX_CHARS = 8, 500

INJECTION = [
    r"ignore\s+(all\s+|any\s+)?(previous|prior|above)\s+instructions",
    r"disregard\s+(all\s+|any\s+)?(previous|prior|above)",
    r"you\s+are\s+now\s+",
    r"new\s+(system\s+)?instructions?\s*:",
    r"system\s+prompt",
    r"<\s*/?\s*system\s*>",
]
SECRETS = [
    r"AKIA[0-9A-Z]{16}",
    r"(bearer|token|api[_-]?key|password|secret)\s*[=:]\s*\S+",
    r"-----BEGIN\s+[A-Z ]*PRIVATE KEY-----",
    r"\b(mb_live_|sk-)[A-Za-z0-9_-]{8,}",
    r"ghp_[A-Za-z0-9]{20,}",
]


def capture_text(prompt):
    """Return the text to store for this prompt, or None to store nothing."""
    prompt = re.sub(r"<private>.*?</private>", "", prompt or "",
                    flags=re.DOTALL | re.IGNORECASE)
    prompt = " ".join(prompt.split())
    if not prompt.lower().startswith(PREFIX):
        return None
    text = prompt[len(PREFIX):].strip()
    if not (MIN_CHARS <= len(text) <= MAX_CHARS):
        return None
    for pat in INJECTION + SECRETS:
        if re.search(pat, text, flags=re.IGNORECASE):
            return None
    return text
