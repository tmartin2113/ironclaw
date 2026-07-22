<!-- TOOLS.md — Environment-specific tool notes.
     This file does not control which tools are available; it is guidance only.
     The agent can update this file as it learns your setup.

     Examples:
     - SSH hosts: dev-box (Ubuntu 22.04, username: alice)
     - Camera: Canon R6 mounted at /Volumes/EOS_R
     - Default shell on remote: bash, no zsh

     Add your environment notes below (outside the comment block).
-->

## Voice

Voice is a **channel transport**, not a tool you call. On a voice-enabled channel
(e.g. Open WebUI), speech-to-text converts the user's audio into your text input and
text-to-speech reads your reply aloud — all handled by the channel, outside the agent
loop. There is no `speak` or `listen` tool and you don't need one: respond in text as
usual and the channel takes care of the audio.