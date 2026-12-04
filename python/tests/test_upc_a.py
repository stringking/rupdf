"""UPC-A barcodes: drawn from rubar_core's encoder and read back by a scanner."""

import io

import pytest
import rupdf

# 40 x 15 mm, the UPC artwork size the packaging files use.
PAGE = (113.39, 42.52)
MM = 72 / 25.4


def _doc(font_path, **element):
    barcode = {
        "type": "upc_a",
        "x": 5 * MM,
        "y": 1.5 * MM,
        "w": 30 * MM,
        "h": 10.5 * MM,
        "value": "19537620368",
        "human_readable": True,
        "font": "default",
        "font_size": 8,
    }
    barcode.update(element)
    return {
        "pages": [{"size": PAGE, "elements": [barcode]}],
        "resources": {"fonts": {"default": {"path": font_path}}},
    }


def _scan(pdf: bytes, scale: float = 600 / 72):
    """Read the page as UPC-A. A UPC-A is an EAN-13 whose first digit is 0,
    and zxing-cpp names it EAN-13 unless asked for UPC-A; asked, it still
    returns 13 digits, so the leading 0 is dropped here."""
    pdfium = pytest.importorskip("pypdfium2")
    zxingcpp = pytest.importorskip("zxingcpp")
    image = pdfium.PdfDocument(pdf)[0].render(scale=scale).to_pil()
    results = zxingcpp.read_barcodes(image, formats=zxingcpp.BarcodeFormat.UPCA)
    return [(r.format.name, r.text[-12:]) for r in results]


def _text(pdf: bytes) -> str:
    pdfium = pytest.importorskip("pypdfium2")
    return pdfium.PdfDocument(pdf)[0].get_textpage().get_text_range()


@pytest.mark.parametrize("element_type", ["upc_a", "upca", "upc-a"])
def test_scans_as_the_upc(font_path, element_type):
    pdf = rupdf.render_pdf(_doc(font_path, type=element_type))
    assert _scan(pdf) == [("UPCA", "195376203688")]


def test_twelve_digits_with_a_right_check_digit(font_path):
    pdf = rupdf.render_pdf(_doc(font_path, value="195376203688"))
    assert _scan(pdf) == [("UPCA", "195376203688")]


def test_a_wrong_check_digit_is_refused(font_path):
    with pytest.raises(rupdf.RupdfError, match="195376203681"):
        rupdf.render_pdf(_doc(font_path, value="195376203681"))


@pytest.mark.parametrize("value", ["1953762036", "1953762036AB", ""])
def test_a_value_that_is_not_a_upc_is_refused(font_path, value):
    with pytest.raises(rupdf.RupdfError):
        rupdf.render_pdf(_doc(font_path, value=value))


def test_digits_are_printed_in_four_groups(font_path):
    pdf = rupdf.render_pdf(_doc(font_path))
    assert _text(pdf).split() == ["1", "95376", "20368", "8"]


def test_without_human_readable_there_is_no_text(font_path):
    pdf = rupdf.render_pdf(_doc(font_path, human_readable=False))
    assert _text(pdf).strip() == ""
    assert _scan(pdf) == [("UPCA", "195376203688")]


def test_too_short_for_the_digits_is_refused(font_path):
    with pytest.raises(rupdf.RupdfError, match="no room"):
        rupdf.render_pdf(_doc(font_path, h=10, font_size=8))


def test_scans_at_print_resolution(font_path):
    """A 203 dpi raster still reads: the bars hold up at a coarse grid."""
    pdf = rupdf.render_pdf(_doc(font_path))
    assert _scan(pdf, scale=203 / 72) == [("UPCA", "195376203688")]
