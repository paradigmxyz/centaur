from __future__ import annotations

import os
import signal
import subprocess
import tempfile
import unittest
from pathlib import Path

import repo_cache_sync


class RepoCacheSyncTest(unittest.TestCase):
    def test_repository_refs_parse_nonempty_entries(self) -> None:
        self.assertEqual(
            repo_cache_sync._repository_refs("acme/one=main bad acme/two=abc123"),
            {"acme/one": "main", "acme/two": "abc123"},
        )

    def test_repository_visibilities_default_invalid_values_to_private(self) -> None:
        self.assertEqual(
            repo_cache_sync._repository_visibilities(
                "acme/public=public acme/private=private acme/typo=internal",
                ["acme/public", "acme/private", "acme/missing", "acme/typo"],
            ),
            {
                "acme/public": "public",
                "acme/private": "private",
                "acme/missing": "private",
                "acme/typo": "private",
            },
        )

    def test_from_env_loads_repository_visibilities(self) -> None:
        old_env = os.environ.copy()
        try:
            os.environ.update(
                {
                    "REPOSITORIES": "acme/public acme/private",
                    "REPOSITORY_VISIBILITIES": "acme/public=public acme/private=bogus",
                    "SYNC_INTERVAL_SECONDS": "10",
                }
            )

            sync = repo_cache_sync.RepoCacheSync.from_env()

            self.assertEqual(
                sync.repository_visibilities,
                {"acme/public": "public", "acme/private": "private"},
            )
        finally:
            os.environ.clear()
            os.environ.update(old_env)

    def test_git_filter_args_default_to_blobless_partial_clone(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sync = repo_cache_sync.RepoCacheSync(
                cache_dir=root / "cache",
                repositories=["acme/centaur"],
                repository_refs={},
                repository_visibilities={},
                sync_interval_seconds=30,
                github_token_file=root / "missing-token",
            )

            self.assertEqual(sync.git_filter_args(), ["--filter", "blob:none"])

    def test_from_env_allows_custom_repo_cache_git_filter(self) -> None:
        old_env = os.environ.copy()
        try:
            os.environ.update(
                {
                    "REPOSITORIES": "acme/centaur",
                    "REPO_CACHE_GIT_FILTER": "tree:0",
                }
            )

            sync = repo_cache_sync.RepoCacheSync.from_env()

            self.assertEqual(sync.git_filter_args(), ["--filter", "tree:0"])
        finally:
            os.environ.clear()
            os.environ.update(old_env)

    def test_from_env_can_disable_repo_cache_git_filter(self) -> None:
        old_env = os.environ.copy()
        try:
            os.environ.update(
                {
                    "REPOSITORIES": "acme/centaur",
                    "REPO_CACHE_GIT_FILTER": "off",
                }
            )

            sync = repo_cache_sync.RepoCacheSync.from_env()

            self.assertEqual(sync.git_filter_args(), [])
        finally:
            os.environ.clear()
            os.environ.update(old_env)

    def test_write_ready_preserves_readiness_format(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            sync = repo_cache_sync.RepoCacheSync(
                cache_dir=root / "cache",
                repositories=["acme/centaur"],
                repository_refs={"acme/centaur": "main"},
                repository_visibilities={"acme/centaur": "public"},
                sync_interval_seconds=30,
                github_token_file=root / "missing-token",
            )

            sync.write_ready()

            lines = (root / "cache" / ".repo-cache-ready").read_text().splitlines()
            self.assertEqual(lines[0], "repositories=acme/centaur")
            self.assertEqual(lines[1], "repository_refs=acme/centaur=main")
            self.assertEqual(lines[2], "repository_visibilities=acme/centaur=public")
            self.assertRegex(lines[3], r"^synced_at=\d{4}-\d{2}-\d{2}T")

    def test_check_ready_validates_fingerprint_and_repos(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo_path = root / "cache" / "private" / "acme" / "centaur" / ".git"
            repo_path.mkdir(parents=True)
            (root / "cache" / "acme").mkdir()
            (root / "cache" / "acme" / "centaur").symlink_to("../private/acme/centaur")
            sync = repo_cache_sync.RepoCacheSync(
                cache_dir=root / "cache",
                repositories=["acme/centaur"],
                repository_refs={"acme/centaur": "main"},
                repository_visibilities={"acme/centaur": "private"},
                sync_interval_seconds=30,
                github_token_file=root / "missing-token",
            )
            sync.write_ready()

            self.assertEqual(sync.check_ready(), 0)
            (root / "cache" / ".repo-cache-ready").write_text(
                "repositories=wrong\n"
                "repository_refs=acme/centaur=main\n"
                "repository_visibilities=acme/centaur=private\n"
            )
            self.assertEqual(sync.check_ready(), 1)

    def test_repository_targets_use_visibility_projection(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sync = repo_cache_sync.RepoCacheSync(
                cache_dir=root / "cache",
                repositories=["acme/public", "acme/private"],
                repository_refs={},
                repository_visibilities={
                    "acme/public": "public",
                    "acme/private": "private",
                },
                sync_interval_seconds=30,
                github_token_file=root / "missing-token",
            )

            self.assertEqual(
                sync.repository_target("acme/public"),
                root / "cache" / "public" / "acme" / "public",
            )
            self.assertEqual(
                sync.repository_target("acme/private"),
                root / "cache" / "private" / "acme" / "private",
            )

    def test_legacy_link_points_to_visibility_projection(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            target = root / "cache" / "public" / "acme" / "docs"
            (target / ".git").mkdir(parents=True)
            sync = repo_cache_sync.RepoCacheSync(
                cache_dir=root / "cache",
                repositories=["acme/docs"],
                repository_refs={},
                repository_visibilities={"acme/docs": "public"},
                sync_interval_seconds=30,
                github_token_file=root / "missing-token",
            )

            sync.update_legacy_link("acme/docs", target)

            link = root / "cache" / "acme" / "docs"
            self.assertTrue(link.is_symlink())
            self.assertEqual(link.resolve(), target.resolve())

    def test_migrate_existing_checkout_moves_old_root_to_projection(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            old = root / "cache" / "acme" / "docs"
            (old / ".git").mkdir(parents=True)
            sync = repo_cache_sync.RepoCacheSync(
                cache_dir=root / "cache",
                repositories=["acme/docs"],
                repository_refs={},
                repository_visibilities={"acme/docs": "public"},
                sync_interval_seconds=30,
                github_token_file=root / "missing-token",
            )

            target = sync.repository_target("acme/docs")
            sync.migrate_existing_checkout("acme/docs", target)

            self.assertTrue((target / ".git").is_dir())
            self.assertFalse(old.exists())

    def test_sync_repo_updates_checkout_after_upstream_tag_moves(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git_env = {
                **os.environ,
                "GIT_CONFIG_GLOBAL": str(root / "gitconfig"),
                "GIT_CONFIG_NOSYSTEM": "1",
                "GIT_AUTHOR_NAME": "test",
                "GIT_AUTHOR_EMAIL": "test@example.com",
                "GIT_COMMITTER_NAME": "test",
                "GIT_COMMITTER_EMAIL": "test@example.com",
            }

            def git(*args: str) -> str:
                return subprocess.run(
                    ["git", *args],
                    check=True,
                    env=git_env,
                    text=True,
                    capture_output=True,
                ).stdout.strip()

            remote = root / "remotes" / "acme" / "docs.git"
            git("init", "-q", "--bare", "-b", "main", str(remote))
            git(
                "config",
                "--global",
                f"url.file://{root / 'remotes'}/.insteadOf",
                "https://github.com/",
            )
            work = root / "work"
            git("clone", "-q", str(remote), str(work))
            git("-C", str(work), "commit", "-q", "--allow-empty", "-m", "one")
            git("-C", str(work), "tag", "v1")
            git("-C", str(work), "push", "-q", "origin", "HEAD:main", "v1")

            sync = repo_cache_sync.RepoCacheSync(
                cache_dir=root / "cache",
                repositories=["acme/docs"],
                repository_refs={},
                repository_visibilities={"acme/docs": "public"},
                sync_interval_seconds=30,
                github_token_file=root / "missing-token",
            )
            sync.git_env = git_env
            sync.sync_repo("acme/docs")

            git("-C", str(work), "commit", "-q", "--allow-empty", "-m", "two")
            git("-C", str(work), "tag", "-f", "v1")
            git("-C", str(work), "push", "-q", "--force", "origin", "HEAD:main", "v1")
            head = git("-C", str(work), "rev-parse", "HEAD")

            sync.sync_repo("acme/docs")

            target = sync.repository_target("acme/docs")
            self.assertEqual(git("-C", str(target), "rev-parse", "HEAD"), head)
            self.assertEqual(git("-C", str(target), "rev-parse", "v1"), head)

    def test_sync_repo_recovers_from_stale_index_lock(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git_env = {
                **os.environ,
                "GIT_CONFIG_GLOBAL": str(root / "gitconfig"),
                "GIT_CONFIG_NOSYSTEM": "1",
                "GIT_AUTHOR_NAME": "test",
                "GIT_AUTHOR_EMAIL": "test@example.com",
                "GIT_COMMITTER_NAME": "test",
                "GIT_COMMITTER_EMAIL": "test@example.com",
            }

            def git(*args: str) -> str:
                return subprocess.run(
                    ["git", *args],
                    check=True,
                    env=git_env,
                    text=True,
                    capture_output=True,
                ).stdout.strip()

            remote = root / "remotes" / "acme" / "docs.git"
            git("init", "-q", "--bare", "-b", "main", str(remote))
            git(
                "config",
                "--global",
                f"url.file://{root / 'remotes'}/.insteadOf",
                "https://github.com/",
            )
            work = root / "work"
            git("clone", "-q", str(remote), str(work))
            git("-C", str(work), "commit", "-q", "--allow-empty", "-m", "one")
            git("-C", str(work), "push", "-q", "origin", "HEAD:main")

            sync = repo_cache_sync.RepoCacheSync(
                cache_dir=root / "cache",
                repositories=["acme/docs"],
                repository_refs={},
                repository_visibilities={"acme/docs": "public"},
                sync_interval_seconds=30,
                github_token_file=root / "missing-token",
            )
            sync.git_env = git_env
            sync.sync_repo("acme/docs")

            # A killed pod or OOM-killed git subprocess leaves index.lock behind.
            target = sync.repository_target("acme/docs")
            (target / ".git" / "index.lock").touch()
            git("-C", str(work), "commit", "-q", "--allow-empty", "-m", "two")
            git("-C", str(work), "push", "-q", "origin", "HEAD:main")
            head = git("-C", str(work), "rev-parse", "HEAD")

            sync.sync_repo("acme/docs")

            self.assertFalse((target / ".git" / "index.lock").exists())
            self.assertEqual(git("-C", str(target), "rev-parse", "HEAD"), head)

    def test_sync_repo_clears_stale_lock_after_visibility_migration(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git_env = {
                **os.environ,
                "GIT_CONFIG_GLOBAL": str(root / "gitconfig"),
                "GIT_CONFIG_NOSYSTEM": "1",
                "GIT_AUTHOR_NAME": "test",
                "GIT_AUTHOR_EMAIL": "test@example.com",
                "GIT_COMMITTER_NAME": "test",
                "GIT_COMMITTER_EMAIL": "test@example.com",
            }

            def git(*args: str) -> str:
                return subprocess.run(
                    ["git", *args],
                    check=True,
                    env=git_env,
                    text=True,
                    capture_output=True,
                ).stdout.strip()

            remote = root / "remotes" / "acme" / "docs.git"
            git("init", "-q", "--bare", "-b", "main", str(remote))
            git(
                "config",
                "--global",
                f"url.file://{root / 'remotes'}/.insteadOf",
                "https://github.com/",
            )
            work = root / "work"
            git("clone", "-q", str(remote), str(work))
            git("-C", str(work), "commit", "-q", "--allow-empty", "-m", "one")
            git("-C", str(work), "push", "-q", "origin", "HEAD:main")

            private_sync = repo_cache_sync.RepoCacheSync(
                cache_dir=root / "cache",
                repositories=["acme/docs"],
                repository_refs={},
                repository_visibilities={"acme/docs": "private"},
                sync_interval_seconds=30,
                github_token_file=root / "missing-token",
            )
            private_sync.git_env = git_env
            private_sync.sync_repo("acme/docs")

            old_target = private_sync.repository_target("acme/docs")
            (old_target / ".git" / "index.lock").touch()
            git("-C", str(work), "commit", "-q", "--allow-empty", "-m", "two")
            git("-C", str(work), "push", "-q", "origin", "HEAD:main")
            head = git("-C", str(work), "rev-parse", "HEAD")

            public_sync = repo_cache_sync.RepoCacheSync(
                cache_dir=root / "cache",
                repositories=["acme/docs"],
                repository_refs={},
                repository_visibilities={"acme/docs": "public"},
                sync_interval_seconds=30,
                github_token_file=root / "missing-token",
            )
            public_sync.git_env = git_env
            public_sync.sync_repo("acme/docs")

            new_target = public_sync.repository_target("acme/docs")
            self.assertFalse((new_target / ".git" / "index.lock").exists())
            self.assertEqual(git("-C", str(new_target), "rev-parse", "HEAD"), head)

    def test_clear_stale_git_locks_removes_only_git_lock_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sync = repo_cache_sync.RepoCacheSync(
                cache_dir=root / "cache",
                repositories=["acme/docs", "acme/uncloned"],
                repository_refs={},
                repository_visibilities={"acme/docs": "public"},
                sync_interval_seconds=30,
                github_token_file=root / "missing-token",
            )
            target = sync.repository_target("acme/docs")
            git_dir = target / ".git"
            (git_dir / "refs" / "heads" / "feature").mkdir(parents=True)
            stale = [
                git_dir / "index.lock",
                git_dir / "HEAD.lock",
                git_dir / "packed-refs.lock",
                git_dir / "refs" / "heads" / "feature" / "topic.lock",
            ]
            kept = [
                git_dir / "HEAD",
                git_dir / "index",
                git_dir / "refs" / "heads" / "main",
                target / "notes.lock",
            ]
            for path in stale + kept:
                path.write_text("x")

            sync.clear_stale_git_locks(target)
            sync.clear_stale_git_locks(sync.repository_target("acme/uncloned"))

            self.assertEqual([path for path in stale if path.exists()], [])
            self.assertEqual([path for path in kept if not path.exists()], [])

    def test_run_forever_exits_cleanly_on_sigterm(self) -> None:
        synced: list[str] = []

        class SignalingSync(repo_cache_sync.RepoCacheSync):
            def configure_git(self) -> None:
                pass

            def sync_repo(self, repo: str) -> None:
                synced.append(repo)
                os.kill(os.getpid(), signal.SIGTERM)

        old_umask = os.umask(0o022)
        try:
            with tempfile.TemporaryDirectory() as tmp:
                sync = SignalingSync(
                    cache_dir=Path(tmp) / "cache",
                    repositories=["acme/one", "acme/two"],
                    repository_refs={},
                    repository_visibilities={},
                    sync_interval_seconds=30,
                    github_token_file=Path(tmp) / "missing-token",
                )
                rc = sync.run_forever()
        finally:
            os.umask(old_umask)

        self.assertEqual(rc, 0)
        self.assertEqual(synced, ["acme/one"])

    def test_git_askpass_reads_token_written_after_env_is_built(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            token_file = Path(tmp) / "token"
            sync = repo_cache_sync.RepoCacheSync(
                cache_dir=Path(tmp) / "cache",
                repositories=["acme/private"],
                repository_refs={},
                repository_visibilities={"acme/private": "private"},
                sync_interval_seconds=30,
                github_token_file=token_file,
            )
            askpass = sync._git_env()["GIT_ASKPASS"]

            def password() -> str:
                return subprocess.run(
                    [askpass, "Password for 'https://x-access-token@github.com': "],
                    check=True,
                    text=True,
                    capture_output=True,
                ).stdout.strip()

            self.assertEqual(password(), "")
            token_file.write_text("first-token\n")
            self.assertEqual(password(), "first-token")
            token_file.write_text("rotated-token\n")
            self.assertEqual(password(), "rotated-token")

    def test_run_forever_restores_repo_cache_umask(self) -> None:
        class StopAfterUmask(repo_cache_sync.RepoCacheSync):
            def configure_git(self) -> None:
                raise RuntimeError("stop")

        old_umask = os.umask(0o077)
        try:
            sync = StopAfterUmask(
                cache_dir=Path("/tmp"),
                repositories=["acme/centaur"],
                repository_refs={},
                repository_visibilities={},
                sync_interval_seconds=30,
                github_token_file=Path("/tmp/missing-token"),
            )
            with self.assertRaises(RuntimeError):
                sync.run_forever()
            current_umask = os.umask(old_umask)
            self.assertEqual(current_umask, 0o022)
        finally:
            os.umask(old_umask)


if __name__ == "__main__":
    unittest.main()
