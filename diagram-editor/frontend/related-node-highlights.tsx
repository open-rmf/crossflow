import { useInternalNode, ViewportPortal } from '@xyflow/react';

/** Space between a node and the outline drawn around it, in flow units. */
const OUTLINE_GAP = 6;

export type RelatedNodeTone = 'error' | 'warning';

function RelatedNodeHighlight({
  nodeId,
  tone,
}: {
  nodeId: string;
  tone: RelatedNodeTone;
}) {
  const node = useInternalNode(nodeId);
  if (!node) {
    return null;
  }

  const { x, y } = node.internals.positionAbsolute;
  const width = node.measured.width ?? node.width ?? 0;
  const height = node.measured.height ?? node.height ?? 0;
  return (
    <div
      data-testid="related-node-highlight"
      data-node-id={nodeId}
      className={`related-node-highlight related-node-highlight-${tone}`}
      style={{
        transform: `translate(${x - OUTLINE_GAP}px, ${y - OUTLINE_GAP}px)`,
        width: width + 2 * OUTLINE_GAP,
        height: height + 2 * OUTLINE_GAP,
      }}
    />
  );
}

export interface RelatedNodeHighlightsProps {
  nodeIds: readonly string[];
  tone: RelatedNodeTone;
}

/**
 * Outline the nodes that the Connection Helper refers to, so that a problem
 * elsewhere in the diagram can be found without reading every operation name.
 */
export function RelatedNodeHighlights({
  nodeIds,
  tone,
}: RelatedNodeHighlightsProps) {
  if (nodeIds.length === 0) {
    return null;
  }

  return (
    <ViewportPortal>
      {nodeIds.map((nodeId) => (
        <RelatedNodeHighlight key={nodeId} nodeId={nodeId} tone={tone} />
      ))}
    </ViewportPortal>
  );
}
