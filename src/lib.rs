#![doc = include_str!("../README.md")]
#![deny(missing_docs)]

/// A trait used to simulate monochrome images.
#[auto_impl::auto_impl(&, &mut, Box, Rc, Arc)]
pub trait Image {
    /// Width of the image.
    fn width(&self) -> u32;

    /// Height of the image.
    fn height(&self) -> u32;

    /// Is this pixel considered set or empty.
    fn has_pixel(&self, x: u32, y: u32) -> bool;

    /// The first column from `x` on of the row `y` that has a pixel, or the width if there is none.
    ///
    /// The scan jumps over the empty pixels before it, so an image that holds its rows in memory can find
    /// it many pixels at a time, for example with [`first_above`]. The default asks [`Self::has_pixel`] for one
    /// pixel after another.
    fn next_pixel(&self, x: u32, y: u32) -> u32 {
        (x..self.width())
            .find(|&x| self.has_pixel(x, y))
            .unwrap_or(self.width())
    }
}

/// Values of a row that [`first_above`] compares a vector at a time.
pub trait RowValue: Copy + PartialOrd {
    /// The position of the first value of `row` above `threshold`.
    fn first_above(row: &[Self], threshold: Self) -> Option<usize>;
}

/// Implements [`RowValue`] for `$value` with the vectors `$vector` of `wide`, `$lanes` values each: one compare
/// per vector, and a search within the first vector that holds a value above the threshold. `wide` compiles the
/// vectors to the instructions that the target enables (two vectors of 128 bits without AVX2, NEON on aarch64).
macro_rules! row_value {
    ($value:ty, $vector:ty, $lanes:literal) => {
        impl RowValue for $value {
            fn first_above(row: &[Self], threshold: Self) -> Option<usize> {
                let limit = <$vector>::splat(threshold);
                let (vectors, rest) = row.as_chunks::<$lanes>();
                let first_in = |values: &[Self]| values.iter().position(|&value| value > threshold);
                for (index, values) in vectors.iter().enumerate() {
                    if <$vector>::from(*values).simd_gt(limit).any() {
                        return first_in(values).map(|position| index * $lanes + position);
                    }
                }
                first_in(rest).map(|position| vectors.len() * $lanes + position)
            }
        }
    };
}

row_value!(u8, wide::u8x32, 32);
row_value!(u16, wide::u16x16, 16);

/// The position of the first value of `row` above `threshold`, for an [`Image::next_pixel`] of a row in memory.
pub fn first_above<T: RowValue>(row: &[T], threshold: T) -> Option<usize> {
    T::first_above(row, threshold)
}

#[derive(PartialEq, Eq)]
enum Marker {
    Start,
    StartOfSegment,
    EndOfSegment,
    End,
}

#[allow(missing_docs)]
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
/// Pixel coordinates returned to the caller.
pub struct Pixel {
    pub x: u32,
    pub y: u32,
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum PS {
    Complete,
    Object,
    Incomplete,
}

#[derive(PartialEq, Eq)]
enum CS {
    NonObject,
    Object,
}

struct Range {
    start: u32,
    end: u32,
}

impl From<u32> for Range {
    fn from(start: u32) -> Self {
        Self { start, end: start }
    }
}

struct LutzObject<Pixels> {
    range: Option<Range>,
    pixels: Pixels,
}

struct LutzState<Img, Pixels: PixelFolder<Img>> {
    img: Img,
    co: genawaiter::rc::Co<Pixels>,
    marker: Box<[Option<Marker>]>,
    obj_stack: Vec<LutzObject<Pixels>>,
    ps: PS,
    cs: CS,
    ps_stack: Vec<PS>,
    store: Box<[Pixels]>,
}

/// A trait that allows to collect pixels into an object.
///
/// This trait is named similarly to the [`Iterator::fold`] method because it's
/// similarly used to fold elements into a single value.
pub trait PixelFolder<Img>: Default {
    /// Add a pixel from the given image and coordinates to the object.
    fn push(&mut self, pixel: Pixel, image: &Img);
    /// Merge another object into this one.
    fn merge(&mut self, other: Self);
}

// Default implementation for collections like Vec<Pixel>.
impl<T: Default + Extend<Pixel> + IntoIterator<Item = Pixel>, Img> PixelFolder<Img> for T {
    fn push(&mut self, item: Pixel, _image: &Img) {
        self.extend(std::iter::once(item));
    }

    fn merge(&mut self, other: Self) {
        self.extend(other);
    }
}

impl<Img: Image, Pixels: PixelFolder<Img>> LutzState<Img, Pixels> {
    fn new(img: Img, co: genawaiter::rc::Co<Pixels>) -> Self {
        Self {
            co,
            marker: std::iter::repeat_with(|| None)
                .take(img.width() as usize + 1)
                .collect(),
            obj_stack: Vec::new(),
            ps: PS::Complete,
            cs: CS::NonObject,
            ps_stack: Vec::new(),
            store: std::iter::repeat_with(Default::default)
                .take(img.width() as usize + 1)
                .collect(),
            img,
        }
    }

    async fn run(mut self) {
        let width = self.img.width();
        for y in 0..=self.img.height() {
            self.ps = PS::Complete;
            self.cs = CS::NonObject;
            let mut x = 0;
            while x <= width {
                if self.cs == CS::NonObject {
                    // Outside of a segment, a pixel without a pixel of the image and without a marker changes
                    // nothing, so the scan jumps to the next pixel of the image or the next marker.
                    let next_pixel = if y == self.img.height() {
                        width
                    } else {
                        self.img.next_pixel(x, y).min(width)
                    };
                    x = self.marker[x as usize..next_pixel as usize]
                        .iter()
                        .position(Option::is_some)
                        .map_or(next_pixel, |position| x + position as u32);
                }
                let newmarker = self.marker[x as usize].take();
                if x != self.img.width() && y != self.img.height() && self.img.has_pixel(x, y) {
                    // Current pixel is part of an object.
                    if self.cs != CS::Object {
                        // Previous pixel is not part of an object, start a new segment.
                        self.start_segment(x);
                    }
                    if let Some(marker) = newmarker {
                        self.process_new_marker(marker, x).await;
                    }
                    // Update current object by current pixel.
                    self.obj_stack
                        .last_mut()
                        .unwrap()
                        .pixels
                        .push(Pixel { x, y }, &self.img);
                } else {
                    // Current pixel is not part of an object.
                    if let Some(marker) = newmarker {
                        self.process_new_marker(marker, x).await;
                    }
                    if self.cs == CS::Object {
                        // Previous pixel was part of an object, finish segment.
                        self.end_segment(x);
                    }
                }
                x += 1;
            }
        }
    }

    fn start_segment(&mut self, x: u32) {
        self.cs = CS::Object;
        self.marker[x as usize] = Some(if self.ps == PS::Object {
            // Pixel touches segment on the preceding scan.
            let range = &mut self.obj_stack.last_mut().unwrap().range;
            if range.is_none() {
                // First pixel of object on the current scan.
                *range = Some(Range::from(x));
                Marker::Start
            } else {
                Marker::StartOfSegment
            }
        } else {
            // Start of a completely new object.
            self.ps_stack.push(self.ps);
            self.ps = PS::Complete;
            self.obj_stack.push(LutzObject {
                range: Some(Range::from(x)),
                pixels: Default::default(),
            });
            Marker::Start
        });
    }

    fn end_segment(&mut self, x: u32) {
        self.cs = CS::NonObject;
        self.marker[x as usize] = Some(if self.ps != PS::Complete {
            // End of a segment but not necessarily of a section.
            self.obj_stack
                .last_mut()
                .unwrap()
                .range
                .as_mut()
                .unwrap()
                .end = x;
            Marker::EndOfSegment
        } else {
            // End of the final segment of an object section.
            self.ps = self.ps_stack.pop().unwrap();
            let obj = self.obj_stack.pop().unwrap();
            self.store[obj.range.unwrap().start as usize] = obj.pixels;
            Marker::End
        });
    }

    async fn process_new_marker(&mut self, newmarker: Marker, x: u32) {
        self.ps = match newmarker {
            Marker::Start => {
                // Start of an object on the preceding scan.
                self.ps_stack.push(self.ps);
                let store = std::mem::take(&mut self.store[x as usize]);
                if self.cs == CS::NonObject {
                    // First encounter with this object.
                    self.ps_stack.push(PS::Complete);
                    // Make the object the current object.
                    self.obj_stack.push(LutzObject {
                        range: None,
                        pixels: store,
                    });
                } else {
                    // Append object to the current object.
                    self.obj_stack.last_mut().unwrap().pixels.merge(store);
                }
                PS::Object
            }
            Marker::StartOfSegment => {
                // Start of a secondary segment of an object on the preceding scan.
                if self.cs == CS::Object && self.ps == PS::Complete {
                    // Current object is joined to the preceding object.
                    self.ps_stack.pop();
                    let obj = self.obj_stack.pop().unwrap();
                    // Join the two objects.
                    let new_top = self.obj_stack.last_mut().unwrap();
                    new_top.pixels.merge(obj.pixels);
                    let k = obj.range.unwrap().start;
                    if new_top.range.is_none() {
                        new_top.range = Some(Range::from(k));
                    } else {
                        self.marker[k as usize] = Some(Marker::StartOfSegment);
                    }
                }
                PS::Object
            }
            Marker::EndOfSegment => PS::Incomplete,
            // Note: there is a typo in the paper, this needs to be 'F' (end) not 'F[0]' again (end of segment).
            Marker::End => {
                // End of an object on the preceding scan.
                let ps = self.ps_stack.pop().unwrap();
                if self.cs == CS::NonObject && ps == PS::Complete {
                    // If there's no more of the current object to come, finish it.
                    let obj = self.obj_stack.pop().unwrap();
                    match obj.range {
                        None => {
                            // Object completed.
                            self.co.yield_(obj.pixels).await;
                        }
                        Some(range) => {
                            // Object completed on this scan.
                            self.marker[range.end as usize] = Some(Marker::End);
                            self.store[range.start as usize] = obj.pixels;
                        }
                    }
                    self.ps_stack.pop().unwrap()
                } else {
                    ps
                }
            }
        }
    }
}

/// Main function that performs object detection in the provided image.
pub fn lutz<Img: Image, Pixels: PixelFolder<Img>>(img: Img) -> impl Iterator<Item = Pixels> {
    genawaiter::rc::Gen::new(move |co| LutzState::new(img, co).run()).into_iter()
}

#[test]
fn test_cshape() {
    struct SampleImage {
        img: image::GrayImage,
    }

    impl Image for SampleImage {
        fn width(&self) -> u32 {
            self.img.width()
        }

        fn height(&self) -> u32 {
            self.img.height()
        }

        fn has_pixel(&self, x: u32, y: u32) -> bool {
            self.img.get_pixel(x, y).0[0] > 20
        }
    }

    let bytes = vec![
        0, 99, 99, 99, 0, //
        0, 99, 0, 89, 0, //
        0, 0, 0, 99, 0, //
        0, 99, 0, 99, 0, //
        0, 99, 99, 99, 0, //
    ];
    let image = SampleImage {
        img: image::GrayImage::from_vec(5, 5, bytes).unwrap(),
    };
    let blobs = lutz::<_, Vec<_>>(image).collect::<Vec<_>>();
    assert_eq!(1, blobs.len(), "Expected 1 blob, got {blobs:#?}");
}

#[test]
fn first_above_finds_the_first_value_above_the_threshold() {
    fn check<T: RowValue + From<u8> + std::fmt::Debug>(length: usize) {
        for first in (0..length).chain([length]) {
            let row = (0..length)
                .map(|index| {
                    T::from(if index == first {
                        200
                    } else {
                        100 + (index % 7) as u8
                    })
                })
                .collect::<Vec<_>>();
            // Values up to 106 lie below the threshold; the one at `first` is above it.
            let expected = (first < length).then_some(first);
            assert_eq!(
                first_above(&row, T::from(150)),
                expected,
                "length {length}, first {first}"
            );
            assert_eq!(first_above(&row, T::from(250)), None, "length {length}");
        }
    }
    for length in [0, 1, 15, 16, 17, 31, 32, 33, 100] {
        check::<u8>(length);
        check::<u16>(length);
    }
}

#[test]
fn jumps_over_empty_pixels_find_the_objects_of_a_scan_of_every_pixel() {
    /// How the image tells the scan where its next pixel is.
    #[derive(Clone, Copy)]
    enum Next {
        /// At the column asked about, so the scan visits every pixel.
        Every,
        /// By `has_pixel`, the default of the trait.
        Default,
        /// By [`first_above`] over the row.
        Blocks,
    }

    struct SampleImage<'a> {
        values: &'a [u16],
        width: u32,
        next: Next,
    }

    impl Image for SampleImage<'_> {
        fn width(&self) -> u32 {
            self.width
        }

        fn height(&self) -> u32 {
            self.values.len() as u32 / self.width
        }

        fn has_pixel(&self, x: u32, y: u32) -> bool {
            self.values[(y * self.width + x) as usize] > 100
        }

        fn next_pixel(&self, x: u32, y: u32) -> u32 {
            match self.next {
                Next::Every => x,
                Next::Default => (x..self.width)
                    .find(|&x| self.has_pixel(x, y))
                    .unwrap_or(self.width),
                Next::Blocks => {
                    let row = &self.values[(y * self.width) as usize..][..self.width as usize];
                    first_above(&row[x as usize..], 100)
                        .map_or(self.width, |position| x + position as u32)
                }
            }
        }
    }

    // A linear congruential generator (Knuth's MMIX constants), so the images are the same in every run.
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = |below: u64| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 11) % below
    };
    // Widths around the block of the scan, and images from nearly empty to nearly full.
    for (width, height, share) in [
        (1, 7, 50),
        (31, 9, 5),
        (32, 8, 30),
        (33, 11, 60),
        (100, 40, 2),
        (257, 13, 90),
    ] {
        let values = (0..width * height)
            .map(|_| {
                if next(100) < share {
                    200
                } else {
                    next(100) as u16
                }
            })
            .collect::<Vec<_>>();
        let objects = |next: Next| {
            let image = SampleImage {
                values: &values,
                width: width as u32,
                next,
            };
            let mut objects = lutz::<_, Vec<Pixel>>(image)
                .map(|mut pixels| {
                    pixels.sort_by_key(|pixel| (pixel.y, pixel.x));
                    pixels
                        .iter()
                        .map(|pixel| (pixel.y, pixel.x))
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();
            objects.sort();
            objects
        };
        let every = objects(Next::Every);
        assert_eq!(
            objects(Next::Default),
            every,
            "{width} by {height}, {share}% set"
        );
        assert_eq!(
            objects(Next::Blocks),
            every,
            "{width} by {height}, {share}% set"
        );
    }
}
