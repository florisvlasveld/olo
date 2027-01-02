//! The installed font families, as a menu offers them: StyledEdit's Font
//! menu, and the fonts of a talk's slides in Viewer.

use crate::{Menu, MenuItem, TextSystem};

/// Families in one submenu: menus don't scroll.
const GROUP: usize = 24;

/// Every family there is, in alphabetical order. Call it on a worker: the
/// first time it reads the system's fonts.
pub fn installed(text: &TextSystem) -> Vec<String> {
    text.preload_system_fonts();
    let mut families: Vec<String> = text.all_font_names().into_iter().filter(|n| !n.starts_with('.')).collect();
    families.sort_by_key(|f| f.to_lowercase());
    families.dedup();
    families
}

/// `families` in submenus titled as a dictionary's pages are, each
/// family's command `command` and its name. Make them once: a window says
/// its menus at every body ([`checking`] checks one).
pub fn menus(families: &[String], command: &str) -> Vec<Menu> {
    let chunks: Vec<&[String]> = families.chunks(GROUP).collect();
    chunks.iter().zip(guide_words(&chunks)).map(|(chunk, title)| chunk.iter().fold(Menu::new(title), |group, f| group.item(f.clone(), format!("{command}{f}")))).collect()
}

/// `menu` with those `groups` after it, `family` checked in them.
pub fn checking(menu: Menu, groups: &[Menu], family: Option<&str>) -> Menu {
    groups.iter().fold(menu, |menu, group| {
        let mut group = group.clone();
        if let Some(family) = family {
            for item in &mut group.items {
                if let MenuItem::Action(a) = item {
                    a.checked = a.label == family;
                }
            }
        }
        menu.submenu(group)
    })
}

/// Titles for alphabetical groups of names, like a dictionary's guide
/// words: each end is cut to the shortest prefix that tells it from the
/// neighbouring group ("Jo – Noto Sans Ar").
fn guide_words(chunks: &[&[String]]) -> Vec<String> {
    fn lcp(a: &str, b: &str) -> usize {
        a.chars().zip(b.chars()).take_while(|(x, y)| x.eq_ignore_ascii_case(y)).count()
    }
    fn cut(name: &str, other: Option<&str>) -> String {
        let n = match other {
            Some(o) => lcp(name, o) + 1,
            // The outer ends just need their first word.
            None => name.split(' ').next().map_or(0, |w| w.chars().count()),
        };
        name.chars().take(n.max(1)).collect::<String>().trim_end().to_owned()
    }
    (0..chunks.len())
        .map(|i| {
            let first = chunks[i].first().map(String::as_str).unwrap_or_default();
            let last = chunks[i].last().map(String::as_str).unwrap_or_default();
            let prev = i.checked_sub(1).and_then(|j| chunks[j].last()).map(String::as_str);
            let next = chunks.get(i + 1).and_then(|c| c.first()).map(String::as_str);
            format!("{} – {}", cut(first, prev), cut(last, next))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn families_come_in_submenus_titled_by_what_tells_them_apart() {
        let names: Vec<String> = (0..24).map(|i| format!("Noto Sans A{i:02}")).chain(["Noto Sans Bengali".into(), "Z003".into()]).collect();
        let menus = super::menus(&names, "family:");
        assert_eq!(menus.iter().map(|m| m.title.as_ref()).collect::<Vec<_>>(), ["Noto – Noto Sans A", "Noto Sans B – Z003"]);
    }
}
