# Changelog

## [0.1.1](https://github.com/ecdobry/plainly/compare/v0.1.0...v0.1.1) (2026-12-10)


### Bug Fixes

* **ci:** build the macOS release on macos-latest ([aff14e1](https://github.com/ecdobry/plainly/commit/aff14e1843ef4d6a93564b8d5de5cb5a83aa9878))

## 0.1.0 (2026-12-10)


### Features

* add plainly, a prose language server for plain-language rules ([2668585](https://github.com/ecdobry/plainly/commit/26685854bfbf054203906bc7ee53bc8b24ab68a8))
* **config:** configure rules from editor settings and plainly.toml ([5b26db9](https://github.com/ecdobry/plainly/commit/5b26db944006afc686061f91a9f28272df2671fc))
* **judge:** configure any System One endpoint with PLAINLY_* variables ([0e4db6b](https://github.com/ecdobry/plainly/commit/0e4db6b08f91c472c3b3092029de70f7e1c77b24))
* take the decisions URL and a key command from the environment ([7f195e6](https://github.com/ecdobry/plainly/commit/7f195e6c70f49f639f29953890d9f812e4ad154b))


### Bug Fixes

* **judge:** allow plain http only for loopback hosts ([8f8cb08](https://github.com/ecdobry/plainly/commit/8f8cb08f44ea7234649ae3ff91cdd746e1b69763))
* **rules:** flag MM-DD as a hint with a fix that is not preferred ([c35f0a4](https://github.com/ecdobry/plainly/commit/c35f0a46b4dd179045e0d0052c6604350ab25fa2))
* **rules:** keep the sentence well formed when deleting a filler word ([57437ec](https://github.com/ecdobry/plainly/commit/57437ec852ccbcda6f0292c00b8f4594a7353c36))
* **server:** log a repeated failure again after a success ([c39c96d](https://github.com/ecdobry/plainly/commit/c39c96dac23db50f744470339c2489bb4457e9b2))
* **server:** prune cached verdicts on close and save ([c05679a](https://github.com/ecdobry/plainly/commit/c05679a97b6957202813b2e11fafc219f634ff51))
* **text:** skip indented code blocks and match fence closers ([2e37306](https://github.com/ecdobry/plainly/commit/2e373060ba513944f20fb214ecee95680836c503))


### Performance Improvements

* **server:** stop sending paragraphs that are gone or bound to fail ([71abfa8](https://github.com/ecdobry/plainly/commit/71abfa8c78b94bb63d6d753752242b66db8533ad))


### Miscellaneous Chores

* release 0.1.0 ([91a61b5](https://github.com/ecdobry/plainly/commit/91a61b567567b48738a007a4e6b1230cdf7f95e2))
