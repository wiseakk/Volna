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
		do shell script "/bin/test -x " & quoted form of kittyExe & " && /bin/test -f " & quoted form of volnaExe
	on error
		display dialog "Volna archive is incomplete: kitty.app or volna is missing next to Volna.app." buttons {"OK"} default button "OK" with icon stop
		return
	end try
	-- nohup + redirection: kitty survives the applet exit and cannot
	-- block it through inherited pipes.
	try
		do shell script "/usr/bin/nohup " & quoted form of kittyExe & " " & quoted form of volnaExe & " >/dev/null 2>&1 &"
	on error errMsg
		display dialog ("Volna could not start inside kitty." & return & return & errMsg) buttons {"OK"} default button "OK" with icon stop
	end try
end run
