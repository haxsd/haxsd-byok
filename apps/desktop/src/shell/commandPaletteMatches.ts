import type { PaletteCommand } from "./commandPaletteCommands";

/** 调用记录的命令 id 前缀：默认列表不列它们（可能有几百条）。 */
export const CALL_COMMAND_PREFIX = "call-";

/** 非空查询时最多给几条。 */
export const QUERY_LIMIT = 14;

/**
 * 空查询的默认列表：列出除调用记录外的全部命令（页面、系统设置、接入模块、动作与模型）。
 *
 * 面板本身可滚动，不再用固定条数或按组名额截断：否则模型库里的大部分模型和后面的
 * 系统设置子项在默认列表里根本看不到。调用记录可能有几百条，仍然不默认列出。
 * 同组命令必须连续输出，避免分组标题重复出现。
 */
export function emptyQueryMatches(commands: PaletteCommand[]): PaletteCommand[] {
  const groups: PaletteCommand[][] = [];
  const indexOfGroup = new Map<string, number>();
  for (const command of commands) {
    if (command.id.startsWith(CALL_COMMAND_PREFIX)) continue;
    const known = indexOfGroup.get(command.group);
    if (known === undefined) {
      indexOfGroup.set(command.group, groups.length);
      groups.push([command]);
    } else {
      groups[known].push(command);
    }
  }
  return groups.flat();
}

/**
 * 命中越靠前分越高，全部字符按顺序出现也算命中（"dvn" 能命中 "Devin"）。
 * 返回 0 表示不命中。
 */
export function matchScore(command: PaletteCommand, query: string): number {
  const label = String(command.label ?? "").toLowerCase();
  const haystack = `${label} ${String(command.hint ?? "").toLowerCase()} ${String(command.keywords ?? "").toLowerCase()}`;
  if (label.startsWith(query)) return 100;
  if (label.includes(query)) return 80;
  if (haystack.includes(query)) return 60;
  let position = 0;
  for (const character of query) {
    position = label.indexOf(character, position);
    if (position < 0) return 0;
    position += 1;
  }
  return 20;
}

/** 面板当前该显示哪些命令。 */
export function paletteMatches(commands: PaletteCommand[], query: string): PaletteCommand[] {
  const trimmed = query.trim().toLowerCase();
  if (!trimmed) return emptyQueryMatches(commands);
  return commands
    .map((command) => ({ command, score: matchScore(command, trimmed) }))
    .filter((entry) => entry.score > 0)
    .sort((left, right) => right.score - left.score)
    .slice(0, QUERY_LIMIT)
    .map((entry) => entry.command);
}
