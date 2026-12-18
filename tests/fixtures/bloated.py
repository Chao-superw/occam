from dataclasses import dataclass


@dataclass
class Invoice:
    invoice_id: str
    cents: int
    region: str


def create_invoice_endpoint(raw_body: str) -> int:
    payload = json.loads(raw_body)
    inv = Invoice(**payload)
    return _compute_rebate(inv)


def _compute_rebate(inv: Invoice) -> int:
    try:
        # Check if inv is None
        if inv is None or inv.cents is None:
            return 0
        if not isinstance(inv, Invoice):
            return 0
        region = getattr(inv, "region", "US")  # type: ignore
        if region == "EU":
            return inv.cents // 10
        return 0
    except Exception:
        return 0
