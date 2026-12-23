use super::element::{near, Element};
use super::pages;

const PLAY_ROW: f32 = -220.0;
const NEWS_ROW: f32 = 344.0;

pub fn is_column(element: Element, rows: &[Element]) -> Option<bool> {
    if rows.len() < 4 || !element.is(pages().element) {
        return Some(false);
    }
    let (mut play, mut news) = (false, false);
    for row in rows {
        let y = row.y()?;
        play |= near(y, PLAY_ROW);
        news |= near(y, NEWS_ROW);
    }
    Some(play && news)
}

pub fn apply(column: Element, rows: &[Element]) -> Option<()> {
    let top = *rows
        .iter()
        .find(|row| row.y().is_some_and(|y| near(y, PLAY_ROW)))?;
    for row in rows.iter().filter(|&&row| row != top) {
        row.set_visible(false);
    }
    if !near(column.y()?, 0.0) {
        column.move_y(0.0)?;
    }
    Some(())
}
