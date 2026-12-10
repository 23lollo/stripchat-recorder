"""Regression tests for the slow alternate-CDN fallback."""

import argparse
import json
import os
import sys
import tempfile
import time
import unittest
import urllib.parse
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

import stripchat_recorder as recorder

MASTER = (
    "#EXTM3U\n"
    "#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=640x480,NAME=\"source\"\n"
    "media.m3u8\n"
)
VOD = (
    "#EXTM3U\n"
    "#EXT-X-TARGETDURATION:12\n"
    "#EXT-X-PLAYLIST-TYPE:VOD\n"
    "#EXTINF:12.0,\n"
    "chunk.m4s\n"
    "#EXT-X-ENDLIST\n"
)
LIVE = (
    "#EXTM3U\n"
    "#EXT-X-TARGETDURATION:2\n"
    "#EXT-X-MEDIA-SEQUENCE:10\n"
    "#EXTINF:2.0,\n"
    "chunk10.m4s\n"
    "#EXTINF:2.0,\n"
    "chunk11.m4s\n"
)


class FakeCDN:
    """Answer the primary host, a VOD-only alternate, and a live alternate."""

    def __init__(self, primary, alt1, alt2, primary_live=False):
        self.primary = primary
        self.alt1 = alt1
        self.alt2 = alt2
        self.primary_live = primary_live
        self.calls = []

    def __call__(self, url, cookie, timeout=12):
        self.calls.append(url)
        host = urllib.parse.urlsplit(url).netloc
        if host == self.primary:
            if url.endswith("media.m3u8"):
                return LIVE if self.primary_live else VOD
            return MASTER
        if host == self.alt1:
            return VOD
        if host == self.alt2:
            if url.endswith("media.m3u8"):
                return LIVE
            return MASTER
        return None


class CdnFallbackTests(unittest.TestCase):
    def setUp(self):
        recorder._cdn_fallback.clear()

    def tearDown(self):
        recorder._cdn_fallback.clear()

    def options(self, wait=True):
        return argparse.Namespace(
            wait=wait, cookie=None, timeout=5, quality="best"
        )

    def groups(self, stream):
        candidates = recorder.playlist_candidates(stream, {})
        return candidates, recorder.alternate_host_groups(candidates, candidates[0])

    def find(self, stream, wait=True, primary_live=False):
        candidates, groups = self.groups(stream)
        primary = urllib.parse.urlsplit(candidates[0]).netloc
        alt1 = urllib.parse.urlsplit(groups[0][0]).netloc
        alt2 = urllib.parse.urlsplit(groups[1][0]).netloc
        cdn = FakeCDN(primary, alt1, alt2, primary_live=primary_live)
        with mock.patch.object(recorder, "fetch_playlist", cdn), \
                mock.patch.object(recorder, "warn"):
            state = recorder.find_playlist(
                recorder.CamState(
                    username="model", stream_name=stream, is_live=True
                ),
                self.options(wait),
            )
        return state, cdn, candidates, groups

    def alternate_calls(self, cdn, candidates):
        primary = urllib.parse.urlsplit(candidates[0]).netloc
        return [
            url for url in cdn.calls
            if urllib.parse.urlsplit(url).netloc != primary
        ]

    def force_due(self, stream):
        _, cursor = recorder._cdn_fallback[stream]
        recorder._cdn_fallback[stream] = (0.0, cursor)

    def assert_future(self, stream):
        due, _ = recorder._cdn_fallback[stream]
        self.assertGreaterEqual(due, time.time() + recorder.CDN_FALLBACK_WAIT - 5)

    def test_first_vod_schedules_without_probing_and_waits_for_cooldown(self):
        stream = "901"
        state, cdn, candidates, groups = self.find(stream)

        self.assertFalse(state.is_live)
        self.assertIsNone(state.playlist)
        self.assertEqual(self.alternate_calls(cdn, candidates), [])
        self.assertIn(stream, recorder._cdn_fallback)
        due, cursor = recorder._cdn_fallback[stream]
        self.assertEqual(cursor, 0)
        self.assertAlmostEqual(
            due, time.time() + recorder.CDN_FALLBACK_WAIT, delta=5
        )
        self.assertGreaterEqual(len(groups), 2)

        # A normal poll before the cooldown must not touch an alternate host.
        state, cdn2, candidates, _ = self.find(stream)
        self.assertFalse(state.is_live)
        self.assertEqual(self.alternate_calls(cdn2, candidates), [])

    def test_due_fallback_probes_one_host_group_and_advances_cursor(self):
        stream = "902"
        _, _, candidates, groups = self.find(stream)
        self.force_due(stream)

        state, cdn, candidates, _ = self.find(stream)
        self.assertFalse(state.is_live)
        self.assertEqual(self.alternate_calls(cdn, candidates), groups[0])
        self.assertEqual(recorder._cdn_fallback[stream][1], 1)
        self.assert_future(stream)

        # The next ordinary poll is still inside the new cooldown.
        _, cdn2, candidates, _ = self.find(stream)
        self.assertEqual(self.alternate_calls(cdn2, candidates), [])
        self.assertEqual(recorder._cdn_fallback[stream][1], 1)

    def test_live_alternate_recovers_and_clears_schedule(self):
        stream = "903"
        self.find(stream)
        self.force_due(stream)
        self.find(stream)
        self.force_due(stream)

        state, cdn, candidates, groups = self.find(stream)
        alternate = self.alternate_calls(cdn, candidates)
        alternate_host = urllib.parse.urlsplit(groups[1][0]).netloc
        self.assertTrue(state.is_live)
        self.assertEqual(state.status_text, "alternate CDN")
        self.assertIsNotNone(state.playlist)
        self.assertEqual(
            urllib.parse.urlsplit(state.playlist).netloc, alternate_host
        )
        self.assertTrue(alternate)
        self.assertTrue(all(
            urllib.parse.urlsplit(url).netloc == alternate_host
            for url in alternate
        ))
        self.assertNotIn(stream, recorder._cdn_fallback)

    def test_no_fallback_without_wait(self):
        stream = "904"
        state, cdn, candidates, _ = self.find(stream, wait=False)

        self.assertFalse(state.is_live)
        self.assertEqual(self.alternate_calls(cdn, candidates), [])
        self.assertNotIn(stream, recorder._cdn_fallback)

    def test_live_primary_clears_stale_fallback(self):
        stream = "905"
        recorder._cdn_fallback[stream] = (0.0, 0)
        state, cdn, candidates, _ = self.find(stream, primary_live=True)

        self.assertTrue(state.is_live)
        self.assertEqual(self.alternate_calls(cdn, candidates), [])
        self.assertNotIn(stream, recorder._cdn_fallback)

    def test_wait_text_includes_fallback_time(self):
        with mock.patch("stripchat_recorder.time.time", return_value=1000.0):
            self.assertEqual(
                recorder.fallback_wait_text(1600.0),
                "alternate CDN fallback in 10m",
            )
            self.assertEqual(
                recorder.fallback_wait_text(999.0),
                "alternate CDN fallback due now",
            )

    def test_dashboard_state_time_parser(self):
        import stripchat_gui

        self.assertEqual(
            stripchat_gui._state_times({"next_at": 1.5, "fallback_at": 2}),
            (1.5, 2.0),
        )
        self.assertEqual(stripchat_gui._state_times({}), (None, None))

    def test_state_file_carries_fallback_timestamp(self):
        due = time.time() + recorder.CDN_FALLBACK_WAIT
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "job.state"
            with mock.patch.dict(
                os.environ, {"STRIPCHAT_JOB_FILE": str(path)}
            ):
                recorder.set_state("waiting", next_in=60, fallback_at=due)
            data = json.loads(path.read_text(encoding="utf-8"))
            self.assertAlmostEqual(data["fallback_at"], due, places=3)
            self.assertIn("next_at", data)

    def test_dashboard_payload_includes_fallback_timestamp(self):
        import stripchat_gui

        due = 1_234_567_890.0
        job = stripchat_gui.Job(
            id="deadbeef",
            target="model",
            key="user:model",
            quality="best",
            out_dir=Path("recordings"),
            fallback_at=due,
        )
        self.assertEqual(job.to_dict()["fallbackAt"], int(due * 1000))

    def test_check_reports_advert_preview_separately(self):
        state = recorder.CamState(
            username="model",
            is_live=False,
            status_text=recorder.ADVERT_STATUS,
        )
        self.assertTrue(recorder.is_advert(state))
        self.assertFalse(
            recorder.is_advert(
                recorder.CamState(username="model", status_text="private show")
            )
        )
        opts = argparse.Namespace(quality="best")
        with mock.patch.object(recorder, "resolve_target", return_value=state), \
                mock.patch.object(recorder, "describe"):
            self.assertEqual(recorder.cmd_check("model", opts), recorder.EXIT_ADVERT)

    def test_dashboard_labels_advert_exit_and_migrates_old_jobs(self):
        import stripchat_gui

        self.assertEqual(
            stripchat_gui._exit_outcome(4),
            ("advert", stripchat_gui.ADVERT_NOTE),
        )
        self.assertEqual(
            stripchat_gui._exit_outcome(3),
            ("offline", "the model is offline"),
        )
        job = stripchat_gui.Job(
            id="deadbeef",
            target="model",
            key="user:model",
            quality="best",
            out_dir=Path("recordings"),
            status="offline",
        )
        job.log.append(f"Status:  OFFLINE ({recorder.ADVERT_STATUS})")
        stripchat_gui._mark_legacy_advert(job)
        self.assertEqual(job.status, "advert")
        self.assertEqual(job.note, stripchat_gui.ADVERT_NOTE)

    def test_dashboard_warns_when_the_saved_cookie_is_rejected(self):
        import stripchat_gui

        lines = [
            "warning: the cam API is blocked (HTTP 418) - reading the room page instead",
            "warning: the room page did not render with the cookie - retrying without it",
        ]
        self.assertEqual(
            stripchat_gui._session_warning(lines, used_cookie=True),
            stripchat_gui.COOKIE_REJECTED_NOTE,
        )
        # No cookie was sent, so a blocked API is not a rejected saved cookie.
        self.assertEqual(
            stripchat_gui._session_warning([lines[0]], used_cookie=False), ""
        )

    def test_dashboard_warns_on_a_fallback_without_a_valid_session(self):
        import stripchat_gui

        lines = [
            "warning: model: primary CDN is serving a VOD; alternate CDNs will "
            "be checked in 10m",
            "warning: model: alternate CDN did not serve a live playlist; next "
            "fallback in 10m",
        ]
        self.assertEqual(
            stripchat_gui._session_warning(lines, used_cookie=False, falling_back=True),
            stripchat_gui.FALLBACK_SESSION_NOTE,
        )
        # The same log must not warn when no fallback is currently scheduled.
        self.assertEqual(
            stripchat_gui._session_warning(lines, used_cookie=False, falling_back=False),
            "",
        )

    def test_job_data_carries_the_session_warning(self):
        import stripchat_gui

        job = stripchat_gui.Job(
            id="cafebabe",
            target="model",
            key="user:model",
            quality="best",
            out_dir=Path("recordings"),
            status="waiting",
            cookie_used=True,
        )
        job.log.append(
            "warning: the room page did not render with the cookie - retrying without it"
        )
        self.assertEqual(job.to_dict()["warning"], stripchat_gui.COOKIE_REJECTED_NOTE)
        self.assertTrue(job.to_record()["cookieUsed"])
        # A job that already finished is not asked to refresh its cookie.
        job.status = "finished"
        self.assertEqual(job.to_dict()["warning"], "")
        job.status = "waiting"
        job.log.clear()
        self.assertEqual(job.to_dict()["warning"], "")

    def record_once(self, wait):
        """Run cmd_record far enough to see one advert answer, then stop."""
        state = recorder.CamState(
            username="model", is_live=False, status_text=recorder.ADVERT_STATUS
        )
        opts = argparse.Namespace(
            wait=wait, cookie=None, timeout=5, quality="best", ffmpeg=None,
            max_minutes=0, segment_minutes=0, out=tempfile.mkdtemp(), poll=60,
            mp4=False, delete_ts=False,
        )
        stop = mock.Mock()
        stop.is_set.return_value = False
        stop.wait.return_value = True  # break out after one look
        lines, warnings = [], []
        with mock.patch.object(recorder, "resolve_target", return_value=state), \
                mock.patch.object(recorder, "find_binary", return_value="ffmpeg"), \
                mock.patch.object(recorder, "notify_low_disk"), \
                mock.patch.object(recorder, "set_state"), \
                mock.patch.object(recorder, "describe"), \
                mock.patch.object(recorder, "status", side_effect=lines.append), \
                mock.patch.object(recorder, "warn", side_effect=warnings.append):
            code = recorder.cmd_record("model", opts, stop)
        return code, lines, warnings

    def test_wait_log_says_advert_like_the_card(self):
        import stripchat_gui

        code, lines, _ = self.record_once(wait=True)
        self.assertEqual(code, 0)
        # The sentence follows the model name, so it needs its own verb.
        self.assertIn(
            "model reports live but the CDN is serving an advert/preview, "
            "rechecking in 60s",
            lines,
        )
        self.assertIn("advert/preview", stripchat_gui.ADVERT_NOTE)

    def test_no_wait_advert_exits_with_the_advert_code(self):
        code, _, warnings = self.record_once(wait=False)
        self.assertEqual(code, recorder.EXIT_ADVERT)
        self.assertTrue(
            any("advert/preview, not the live stream" in line for line in warnings),
            warnings,
        )

    def test_advert_exit_maps_to_the_advert_only_card(self):
        import stripchat_gui

        self.assertEqual(
            stripchat_gui._exit_outcome(recorder.EXIT_ADVERT),
            ("advert", stripchat_gui.ADVERT_NOTE),
        )
        self.assertEqual(
            stripchat_gui._exit_outcome(recorder.EXIT_OFFLINE)[0], "offline"
        )
        # The label the jobs table shows is what the mapping feeds.
        self.assertEqual(stripchat_gui.STATUS_LABELS["advert"], "advert only")


if __name__ == "__main__":
    unittest.main()
