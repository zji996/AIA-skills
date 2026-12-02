# 编写不依赖计时的测试

本仓测试以黑盒 CLI 子进程方式在多核并行下运行，**避免用墙钟时间代替确定性同步**。

## 静态门禁（`scripts/check.sh`）

`scripts/check.sh` 的 AST 检查扫描 `tests/test_*.py`，拦截以下容易偶发失败的写法：
- 测试函数内裸 `time.sleep(...)`（确有必要时行尾加 `# sleep-ok: <原因>`）
- 手写 `while ... time.time()` 轮询循环（豁免 `# poll-ok: <原因>`）
- `< 1.0s` 或 `< 1000ms` 的紧墙钟断言（豁免 `# wall-clock-ok: <原因>`）
- `until(...read_text())` 与测试内裸 `os.kill(pid, 0)`（豁免 `# until-ok: <原因>` / `# kill-ok: <原因>`）

## 运行方式

```sh
./scripts/verify.sh
python3 scripts/run-tests.py -k <用例名> --repeat 5
```

含 `ThreadPoolExecutor` 或标记 `_stress_serial = True` 的压测用例会由 `scripts/run-tests.py` 自动拆出并行 worker 池串行执行。
