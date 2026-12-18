export interface Page<T> { page: number; total: number; items: T[] }
export interface Person { id: number; name: string; photoCount: number; faceCount: number; thumbnail: string | null; avatarFaceId: number | null; important: boolean }
export interface Face { id: number; fileId: number; fileName: string; personId: number | null; personName: string | null; thumbnail: string; bbox: number[]; manual: boolean; ignored: boolean; needsReview: boolean }
export interface SimilarFaceCriteria { targetPersonId: number; anchorFaceId: number; threshold: number }
export interface SimilarFace { faceId: number; fileId: number; score: number; sourcePersonId: number | null; sourcePersonName: string | null; thumbnail: string; token: string }
export interface SimilarFaceResults { anchorToken: string; faces: Page<SimilarFace> }
export interface PersonSuggestion { id: number; name: string }
export interface FaceSuggestions { featureVersion: string; faces: { faceId: number; people: PersonSuggestion[] }[] }
export interface GroupingParameters { threshold: number; margin: number }
export interface GroupingSettings { featureVersion: string; parameters: GroupingParameters; defaults: GroupingParameters }
export interface PendingGroup { id: number; count: number; thumbnail: string }
export interface PendingOverview { token: string; resumedGroupId: number | null; ungroupedCount: number; groups: Page<PendingGroup> }
export interface PendingView { token: string; groupId: number | null }
export interface PendingGroupResume { groupId: number; faceIds: number[] }
export type FaceEditKind = "assign" | "ignore" | "restore" | "unassign";
export interface PeopleStatus {
  modelId: string; needsRebuild: boolean; rebuildReason: string | null;
  scanId: number; enabled: boolean; running: boolean; queued: boolean;
  total: number; indexed: number; pending: number; failed: number; reused: number;
  needsPrune: boolean; taskError?: string;
  writable: boolean; message: string | null; pendingFaces: number; ignoredFaces: number;
  undoDescription: string | null; autoGrouping: boolean; groupingSettings: GroupingSettings | null;
}
export interface Month { month: string | null; count: number }
export function personName(person: { id: number; name: string }): string { return person.name || `未命名人物 ${person.id}`; }
