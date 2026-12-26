//! The dead-man claim race, many times over: `confirm` and helperd's fire (and the sh script's `mkdir`) race
//! for `<dir>/claimed`. Exactly one wins, and the loser must learn who won: `fire` honours a claim by `confirm`
//! and treats an empty name as its own (a holder that died), so a loser that reads the name before the winner
//! wrote it would roll back a change the person just confirmed.

use bold_helperd::deadman::{claim, Claim};
use std::sync::{Arc, Barrier};

#[test]
fn confirm_and_fire_race_for_one_claim() {
    let root = std::env::temp_dir().join(format!("bfd{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let rounds = (bold_fuzz::iters() / 4).clamp(200, 100_000);
    let mut empty_seen = 0u64;
    for i in 0..rounds {
        let dir = root.join(format!("d{}", i % 64));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let barrier = Arc::new(Barrier::new(3));
        let racers: Vec<_> = ["confirm", "helperd", "deadman"]
            .into_iter()
            .map(|by| {
                let (dir, barrier) = (dir.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    (by, claim(&dir, by).unwrap())
                })
            })
            .collect();
        let results: Vec<(&str, Claim)> = racers.into_iter().map(|t| t.join().unwrap()).collect();
        let winners: Vec<&str> = results
            .iter()
            .filter(|(_, c)| *c == Claim::Mine)
            .map(|(by, _)| *by)
            .collect();
        assert_eq!(winners.len(), 1, "round {i}: winners {winners:?}");
        for (by, c) in &results {
            if let Claim::Taken(name) = c {
                if name.is_empty() {
                    empty_seen += 1;
                }
                assert_eq!(
                    name, winners[0],
                    "round {i}: {by} lost to {} but read the holder as {name:?}",
                    winners[0]
                );
            }
        }
    }
    let _ = std::fs::remove_dir_all(&root);
    eprintln!("fuzz deadman_claim: {rounds} rounds of 3 racers, {empty_seen} empty reads");
}
