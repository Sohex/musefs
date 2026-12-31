from musefs._common.sync import ArtImage, Record
from musefs._core import images, oversized


def test_no_images_returns_empty_list(fake_metadata):
    assert images(fake_metadata()) == []


def test_all_images_returned_in_order_with_types(fake_metadata, fake_image):
    front = fake_image(b"FRONT", "image/jpeg", front=True, maintype="front")
    back = fake_image(b"BACK", "image/png", front=False, maintype="back")
    assert images(fake_metadata(images=[front, back])) == [
        ArtImage(b"FRONT", "image/jpeg", 3, ""),
        ArtImage(b"BACK", "image/png", 4, ""),
    ]


def test_unknown_maintype_front_image_maps_to_3(fake_metadata, fake_image):
    img = fake_image(b"X", "image/jpeg", front=True, maintype="obi")
    assert images(fake_metadata(images=[img]))[0].picture_type == 3


def test_unknown_maintype_non_front_maps_to_0(fake_metadata, fake_image):
    img = fake_image(b"X", "image/jpeg", front=False, maintype="obi")
    assert images(fake_metadata(images=[img]))[0].picture_type == 0


def test_missing_maintype_falls_back_to_front_detection(fake_metadata, fake_image):
    img = fake_image(b"X", "image/jpeg", front=True)  # no maintype attribute
    assert images(fake_metadata(images=[img]))[0].picture_type == 3


def test_unsavable_image_skipped(fake_metadata, fake_image):
    hidden = fake_image(b"X", "image/jpeg", can_be_saved_to_tags=False)
    keep = fake_image(b"Y", "image/png", maintype="front")
    out = images(fake_metadata(images=[hidden, keep]))
    assert [i.data for i in out] == [b"Y"]


def test_comment_becomes_description(fake_metadata, fake_image):
    img = fake_image(b"X", "image/jpeg", maintype="booklet", comment="page 1")
    a = images(fake_metadata(images=[img]))[0]
    assert a.picture_type == 5
    assert a.description == "page 1"


def test_oversized_names_each_picture_once():
    limit = 16_711_680
    fits = ArtImage(bytes(limit), "image/png")
    over = ArtImage(bytes(limit + 1), "image/png")
    big = ArtImage(bytes(30_000_000), "image/png")
    records = [
        Record(key="/m/0.flac", art=[fits]),
        Record(key="/m/1.flac", art=[fits, over]),
        Record(key="/m/2.flac", art=[big, over, over]),
        Record(key="/m/3.flac", art=[over]),
        Record(key="/m/4.flac", art=None),
    ]
    limited = "the limit is 15.9 MiB) and was left out"
    assert oversized(records) == [
        f"a picture of /m/1.flac and 2 more is too large (16.0 MiB, {limited}",
        f"a picture of /m/2.flac is too large (28.7 MiB, {limited}",
    ]
    assert oversized(records[:1]) == []
