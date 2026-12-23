use gpui::{
    Div, LineCap, LineJoin, ParentElement, PathBuilder, PathStyle, Pixels, Point, StrokeOptions,
    Styled, canvas, div, point,
};

use crate::ui::px;

const GRID: f32 = 24.;

pub struct Shape {
    width: f32,
    draw: fn(&mut Pen),
}

pub const BAR: Shape = Shape {
    width: 2.,
    draw: |pen| {
        pen.move_to(4., 12.);
        pen.line_to(20., 12.);
    },
};

pub const CHEVRON_DOWN: Shape = Shape {
    width: 2.,
    draw: |pen| {
        pen.move_to(6., 9.);
        pen.line_to(12., 15.);
        pen.line_to(18., 9.);
    },
};

pub const CHEVRON_RIGHT: Shape = Shape {
    width: 2.,
    draw: |pen| {
        pen.move_to(9., 6.);
        pen.line_to(15., 12.);
        pen.line_to(9., 18.);
    },
};

pub const CHECK_BOLD: Shape = Shape {
    width: 2.5,
    draw: |pen| {
        pen.move_to(5., 13.);
        pen.line_to(9., 17.);
        pen.line_to(19., 7.);
    },
};

pub const REFRESH: Shape = Shape {
    width: 2.,
    draw: |pen| {
        pen.move_to(3., 12.);
        pen.arc_to(9., 12., 3.);
        pen.arc_to(9.75, 18.74, 5.74);
        pen.line_to(21., 8.);
        pen.move_to(21., 3.);
        pen.line_to(21., 8.);
        pen.line_to(16., 8.);
        pen.move_to(21., 12.);
        pen.arc_to(9., 12., 21.);
        pen.arc_to(9.75, 5.26, 18.26);
        pen.line_to(3., 16.);
        pen.move_to(8., 16.);
        pen.line_to(3., 16.);
        pen.line_to(3., 21.);
    },
};

#[derive(Clone, Copy)]
pub struct Pose {
    pub turn: f32,
    pub scale: f32,
    pub drop: f32,
}

impl Default for Pose {
    fn default() -> Self {
        Self {
            turn: 0.,
            scale: 1.,
            drop: 0.,
        }
    }
}

pub struct Pen {
    path: PathBuilder,
    center: Point<Pixels>,
    unit: Pixels,
    turn: (f32, f32),
}

impl Pen {
    fn at(&self, x: f32, y: f32) -> Point<Pixels> {
        let (sin, cos) = self.turn;
        let (x, y) = (x - GRID / 2., y - GRID / 2.);
        self.center
            + point(
                self.unit * (x * cos - y * sin),
                self.unit * (x * sin + y * cos),
            )
    }

    fn move_to(&mut self, x: f32, y: f32) {
        let to = self.at(x, y);
        self.path.move_to(to);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        let to = self.at(x, y);
        self.path.line_to(to);
    }

    fn arc_to(&mut self, radius: f32, x: f32, y: f32) {
        let (radius, to) = (self.unit * radius, self.at(x, y));
        self.path
            .arc_to(point(radius, radius), Pixels::ZERO, false, true, to);
    }
}

pub fn glyph(shape: &'static Shape, size: f32, pose: Pose) -> Div {
    let painted = canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let base = bounds.size.width / GRID;
            let unit = base * pose.scale;
            let style = StrokeOptions {
                line_width: f32::from(unit * shape.width),
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..StrokeOptions::default()
            };
            let mut pen = Pen {
                path: PathBuilder::fill().with_style(PathStyle::Stroke(style)),
                center: bounds.center() + point(Pixels::ZERO, base * pose.drop),
                unit,
                turn: pose.turn.sin_cos(),
            };
            (shape.draw)(&mut pen);
            if let Ok(path) = pen.path.build() {
                window.paint_path(path, window.text_style().color);
            }
        },
    );
    div().flex_none().size(px(size)).child(painted.size_full())
}
