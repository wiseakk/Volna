-- Volna macOS launcher.
--
-- Double-click entry point of the macOS archive: starts Volna inside the
-- bundled kitty terminal, which draws the real cover art (Kitty graphics
-- protocol). Everything is located relative to this app bundle, so the
-- archive works wherever it is extracted. CI compiles this file into
-- Volna.app with osacompile.
on run
	set baseDir to do shell script "/usr/bin/dirname " & quoted form of (POSIX path of (path to me))
	set kittyExe to baseDir & "/kitty.app/Contents/MacOS/kitty"
	set volnaExe to baseDir & "/volna"
	try
		do shell script "/bin/test -x " & quoted form of kittyExe & " && /bin/test -x " & quoted form of volnaExe
	on error
		display dialog "Volna archive is incomplete: kitty.app or volna is missing next to Volna.app." buttons {"OK"} default button "OK" with icon stop
		return
	end try
	-- The frozen kitty importer misdecodes non-ASCII bundle paths.
	-- Only relocate kitty, keeping Volna, mpv and its data at the source.
	try
		set commandLine to quoted form of kittyExe & " --override macos_quit_when_last_window_closed=yes " & quoted form of volnaExe
		if (do shell script "if /usr/bin/printf '%s' " & quoted form of baseDir & " | LC_ALL=C /usr/bin/grep -q '[^ -~]'; then echo yes; else echo no; fi") is "yes" then
			set tempDir to do shell script "/usr/bin/mktemp -d /private/tmp/VolnaKitty.XXXXXXXX"
			set tempKitty to tempDir & "/kitty.app"
			set cleanup to "/bin/rm -rf -- " & quoted form of tempDir
			try
				do shell script "/bin/cp -cR " & quoted form of (baseDir & "/kitty.app") & " " & quoted form of tempKitty & " || /usr/bin/ditto " & quoted form of (baseDir & "/kitty.app") & " " & quoted form of tempKitty
			on error copyError
				do shell script cleanup
				error copyError
			end try
			set commandLine to "trap " & quoted form of cleanup & " EXIT; " & quoted form of (tempKitty & "/Contents/MacOS/kitty") & " --override macos_quit_when_last_window_closed=yes " & quoted form of volnaExe
		end if
		do shell script "LANG=en_US.UTF-8 /usr/bin/nohup /bin/sh -c " & quoted form of commandLine & " >/dev/null 2>&1 &"
	on error errMsg
		display dialog ("Volna could not start inside kitty." & return & return & errMsg) buttons {"OK"} default button "OK" with icon stop
	end try
end run
