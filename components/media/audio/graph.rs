/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{RefCell, RefMut};
use std::{cmp, fmt, hash};

use malloc_size_of::MallocSizeOf as MallocSizeOfTrait;
use malloc_size_of_derive::MallocSizeOf;
use petgraph::Direction;
use petgraph::algo::tarjan_scc;
use petgraph::graph::DefaultIx;
use petgraph::stable_graph::{NodeIndex, StableGraph};
use petgraph::visit::{DfsPostOrder, EdgeRef, Reversed};
use rustc_hash::FxHashSet;
use smallvec::SmallVec;

use crate::audio_node::{AudioNodeEngine, BlockInfo, ChannelCountMode, ChannelInterpretation};
use crate::block::{Block, Chunk};
use crate::destination_node::DestinationNode;
use crate::listener::AudioListenerNode;
use crate::param::ParamType;

#[derive(Clone, Copy, PartialEq, Eq, Ord, PartialOrd, Hash, Debug, MallocSizeOf)]
/// A unique identifier for nodes in the graph. Stable
/// under graph mutation.
pub struct NodeId(#[ignore_malloc_size_of = "External Type"] NodeIndex<DefaultIx>);

impl NodeId {
    pub fn input(self, port: u32) -> PortId<InputPort> {
        PortId(self, PortIndex::Port(port))
    }
    pub fn param(self, param: ParamType) -> PortId<InputPort> {
        PortId(self, PortIndex::Param(param))
    }
    pub fn output(self, port: u32) -> PortId<OutputPort> {
        PortId(self, PortIndex::Port(port))
    }
    pub(crate) fn listener(self) -> PortId<InputPort> {
        PortId(self, PortIndex::Listener(()))
    }
}

/// A zero-indexed "port" for a node. Most nodes have one
/// input and one output port, but some may have more.
/// For example, a channel splitter node will have one output
/// port for each channel.
///
/// These are essentially indices into the Chunks
///
/// Kind is a zero sized type and is useful for distinguishing
/// between input and output ports (which may otherwise share indices)
#[derive(Clone, Copy, PartialEq, Eq, Ord, PartialOrd, Hash, Debug, MallocSizeOf)]
pub enum PortIndex<Kind: PortKind> {
    Port(u32),
    Param(Kind::ParamId),
    /// special variant only used for the implicit connection
    /// from listeners to params
    Listener(Kind::Listener),
}

impl<Kind: PortKind> PortId<Kind> {
    pub fn node(&self) -> NodeId {
        self.0
    }
}

pub trait PortKind {
    type ParamId: Copy
        + Eq
        + PartialEq
        + Ord
        + PartialOrd
        + hash::Hash
        + fmt::Debug
        + MallocSizeOfTrait;
    type Listener: Copy
        + Eq
        + PartialEq
        + Ord
        + PartialOrd
        + hash::Hash
        + fmt::Debug
        + MallocSizeOfTrait;
}

/// An identifier for a port.
#[derive(Clone, Copy, PartialEq, Eq, Ord, PartialOrd, Hash, Debug, MallocSizeOf)]
pub struct PortId<Kind: PortKind>(NodeId, PortIndex<Kind>);

#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Debug, MallocSizeOf)]
/// Marker type for denoting that the port is an input port
/// of the node it is connected to
pub struct InputPort;
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Debug, MallocSizeOf)]
/// Marker type for denoting that the port is an output port
/// of the node it is connected to
pub struct OutputPort;

impl PortKind for InputPort {
    type ParamId = ParamType;
    type Listener = ();
}

#[derive(Debug, Hash, PartialOrd, Ord, PartialEq, Eq, Copy, Clone, MallocSizeOf)]
pub enum Void {}

impl PortKind for OutputPort {
    // Params are only a feature of input ports. By using an empty type here
    // we ensure that the PortIndex enum has zero overhead for outputs,
    // taking up no extra discriminant space and eliminating PortIndex::Param
    // branches entirely from the compiled code
    type ParamId = Void;
    type Listener = Void;
}

pub struct AudioGraph {
    graph: StableGraph<Node, Edge>,
    dest_id: NodeId,
    dests: Vec<NodeId>,
    listener_id: NodeId,
    topology_dirty: bool,
    cached_cycle_nodes: FxHashSet<NodeIndex<DefaultIx>>,
    cached_visit_order: Vec<NodeIndex<DefaultIx>>,
}

pub(crate) struct Node {
    node: RefCell<Box<dyn AudioNodeEngine>>,
}

/// An edge in the graph
///
/// This connects one or more pair of ports between two
/// nodes, each connection represented by a `Connection`.
/// WebAudio allows for multiple connections to/from the same port
/// however it does not allow for duplicate connections between pairs
/// of ports
pub(crate) struct Edge {
    connections: SmallVec<[Connection; 1]>,
}

impl Edge {
    /// Find if there are connections between two given ports, return the index
    fn has_between(
        &self,
        output_idx: PortIndex<OutputPort>,
        input_idx: PortIndex<InputPort>,
    ) -> bool {
        self.connections
            .iter()
            .any(|e| e.input_idx == input_idx && e.output_idx == output_idx)
    }

    fn remove_by_output(&mut self, output_idx: PortIndex<OutputPort>) {
        self.connections.retain(|i| i.output_idx != output_idx)
    }

    fn remove_by_input(&mut self, input_idx: PortIndex<InputPort>) {
        self.connections.retain(|i| i.input_idx != input_idx)
    }

    fn remove_by_pair(
        &mut self,
        output_idx: PortIndex<OutputPort>,
        input_idx: PortIndex<InputPort>,
    ) {
        self.connections
            .retain(|i| i.output_idx != output_idx || i.input_idx != input_idx)
    }
}

/// A single connection between ports
struct Connection {
    /// The index of the port on the input node
    /// This is actually the /output/ of this edge
    input_idx: PortIndex<InputPort>,
    /// The index of the port on the output node
    /// This is actually the /input/ of this edge
    output_idx: PortIndex<OutputPort>,
    /// When the from node finishes processing, it will push
    /// its data into this cache for the input node to read
    cache: RefCell<Option<Block>>,
}

impl AudioGraph {
    pub fn new(channel_count: u8) -> Self {
        let mut graph = StableGraph::new();
        let dest_id =
            NodeId(graph.add_node(Node::new(Box::new(DestinationNode::new(channel_count)))));
        let listener_id = NodeId(graph.add_node(Node::new(Box::new(AudioListenerNode::new()))));
        AudioGraph {
            graph,
            dest_id,
            dests: vec![dest_id],
            listener_id,
            topology_dirty: true,
            cached_cycle_nodes: FxHashSet::default(),
            cached_visit_order: Vec::new(),
        }
    }

    /// Create a node, obtain its id
    pub(crate) fn add_node(&mut self, node: Box<dyn AudioNodeEngine>) -> NodeId {
        self.topology_dirty = true;
        NodeId(self.graph.add_node(Node::new(node)))
    }

    /// Connect an output port to an input port
    ///
    /// The edge goes *from* the output port *to* the input port, connecting two nodes
    pub fn add_edge(&mut self, out: PortId<OutputPort>, inp: PortId<InputPort>) {
        let edge = self
            .graph
            .edges(out.node().0)
            .find(|e| e.target() == inp.node().0)
            .map(|e| e.id());
        if let Some(e) = edge {
            // .find(|e| e.weight().has_between(out.1, inp.1));
            let w = self
                .graph
                .edge_weight_mut(e)
                .expect("This edge is known to exist");
            if w.has_between(out.1, inp.1) {
                return;
            }
            w.connections.push(Connection::new(inp.1, out.1))
        } else {
            // add a new edge
            self.graph
                .add_edge(out.node().0, inp.node().0, Edge::new(inp.1, out.1));
        }
        self.topology_dirty = true;
    }

    /// Disconnect all outgoing connections from a node
    ///
    /// <https://webaudio.github.io/web-audio-api/#dom-audionode-disconnect>
    pub fn disconnect_all_from(&mut self, node: NodeId) {
        let edges = self.graph.edges(node.0).map(|e| e.id()).collect::<Vec<_>>();
        if !edges.is_empty() {
            for edge in edges {
                self.graph.remove_edge(edge);
            }
            self.topology_dirty = true;
        }
    }

    /// Disconnect all outgoing connections from a node's output
    ///
    /// <https://webaudio.github.io/web-audio-api/#dom-audionode-disconnect-output>
    pub fn disconnect_output(&mut self, out: PortId<OutputPort>) {
        let candidates: Vec<_> = self
            .graph
            .edges(out.node().0)
            .map(|e| (e.id(), e.target()))
            .collect();
        if !candidates.is_empty() {
            for (edge, to) in candidates {
                let mut e = self
                    .graph
                    .remove_edge(edge)
                    .expect("Edge index is known to exist");
                e.remove_by_output(out.1);
                if !e.connections.is_empty() {
                    self.graph.add_edge(out.node().0, to, e);
                }
            }
            self.topology_dirty = true;
        }
    }

    /// Disconnect connections from a node to another node
    ///
    /// <https://webaudio.github.io/web-audio-api/#dom-audionode-disconnect-destinationnode>
    pub fn disconnect_between(&mut self, from: NodeId, to: NodeId) {
        let edge = self
            .graph
            .edges(from.0)
            .find(|e| e.target() == to.0)
            .map(|e| e.id());
        if let Some(i) = edge {
            self.graph.remove_edge(i);
            self.topology_dirty = true;
        }
    }

    /// Disconnect all outgoing connections from a node's output to another node
    ///
    /// <https://webaudio.github.io/web-audio-api/#dom-audionode-disconnect-destinationnode-output>
    pub fn disconnect_output_between(&mut self, out: PortId<OutputPort>, to: NodeId) {
        let edge = self
            .graph
            .edges(out.node().0)
            .find(|e| e.target() == to.0)
            .map(|e| e.id());
        if let Some(edge) = edge {
            let mut e = self
                .graph
                .remove_edge(edge)
                .expect("Edge index is known to exist");
            e.remove_by_output(out.1);
            if !e.connections.is_empty() {
                self.graph.add_edge(out.node().0, to.0, e);
            }
            self.topology_dirty = true;
        }
    }

    /// Disconnect all outgoing connections from a node to another node's input
    ///
    /// Only used in WebAudio for disconnecting audio params
    ///
    /// <https://webaudio.github.io/web-audio-api/#dom-audionode-disconnect-destinationparam>
    pub fn disconnect_to(&mut self, node: NodeId, inp: PortId<InputPort>) {
        let edge = self
            .graph
            .edges(node.0)
            .find(|e| e.target() == inp.node().0)
            .map(|e| e.id());
        if let Some(edge) = edge {
            let mut e = self
                .graph
                .remove_edge(edge)
                .expect("Edge index is known to exist");
            e.remove_by_input(inp.1);
            if !e.connections.is_empty() {
                self.graph.add_edge(node.0, inp.node().0, e);
            }
            self.topology_dirty = true;
        }
    }

    /// Disconnect all outgoing connections from a node's output to another node's input
    ///
    /// <https://webaudio.github.io/web-audio-api/#dom-audionode-disconnect-destinationnode-output-input>
    /// <https://webaudio.github.io/web-audio-api/#dom-audionode-disconnect-destinationparam-output>
    pub fn disconnect_output_between_to(
        &mut self,
        out: PortId<OutputPort>,
        inp: PortId<InputPort>,
    ) {
        let edge = self
            .graph
            .edges(out.node().0)
            .find(|e| e.target() == inp.node().0)
            .map(|e| e.id());
        if let Some(edge) = edge {
            let mut e = self
                .graph
                .remove_edge(edge)
                .expect("Edge index is known to exist");
            e.remove_by_pair(out.1, inp.1);
            if !e.connections.is_empty() {
                self.graph.add_edge(out.node().0, inp.node().0, e);
            }
            self.topology_dirty = true;
        }
    }

    /// Get the id of the destination node in this graph
    ///
    /// All graphs have a destination node, with one input port
    pub fn dest_id(&self) -> NodeId {
        self.dest_id
    }

    /// Add additional terminator nodes
    pub fn add_extra_dest(&mut self, dest: NodeId) {
        self.dests.push(dest);
        self.topology_dirty = true;
    }

    /// Get the id of the AudioListener in this graph
    ///
    /// All graphs have a single listener, with no ports (but nine AudioParams)
    ///
    /// N.B. The listener actually has a single output port containing
    /// its position data for the block, however this should
    /// not be exposed to the DOM.
    pub fn listener_id(&self) -> NodeId {
        self.listener_id
    }

    fn rebuild_topology_if_needed(&mut self) {
        if !self.topology_dirty {
            return;
        }
        self.cached_cycle_nodes = self.detect_nodes_in_cycles();
        self.cached_visit_order.clear();
        let reversed = Reversed(&self.graph);
        let mut visit = DfsPostOrder::empty(reversed);
        for dest in &self.dests {
            visit.move_to(dest.0);
            while let Some(ix) = visit.next(reversed) {
                self.cached_visit_order.push(ix);
            }
        }
        self.topology_dirty = false;
    }

    /// For a given block, process all the data on this graph
    ///
    /// This implements steps 4.2 and parts of 4.4 from
    /// <https://webaudio.github.io/web-audio-api/#rendering-loop>
    pub fn process(&mut self, info: &BlockInfo) -> Chunk {
        // Step 4.2. Order the AudioNodes of the BaseAudioContext to be processed.
        self.rebuild_topology_if_needed();

        let mut blocks: SmallVec<[SmallVec<[Block; 1]>; 1]> = SmallVec::new();
        let mut output_counts: SmallVec<[u32; 1]> = SmallVec::new();

        for idx in 0..self.cached_visit_order.len() {
            let ix = self.cached_visit_order[idx];
            {
                let mut curr = self.graph[ix].node.borrow_mut();

                if !self.cached_cycle_nodes.is_empty() && self.cached_cycle_nodes.contains(&ix) {
                    // Step 4.2.7. If nodes contains cycles, mute all the AudioNodes
                    // that are part of this cycle, and remove them from nodes.
                    let chunk = curr.as_mut().mute_node();
                    if curr.output_count() == 0 {
                        // Step 4.4.5. If this AudioNode is a destination node, record
                        // the input of this AudioNode.
                        curr.process(chunk, info);
                    } else {
                        // Step 4.4.6. Else, process the input buffer, and make
                        // available for reading the resulting buffer.
                        self.fill_node_cache_with_silence(ix, curr.output_count());
                    }
                    continue;
                }

                let mut chunk = Chunk::default();
                chunk
                    .blocks
                    .resize(curr.input_count() as usize, Default::default());

                // if we have inputs, collect all the computed blocks
                // and construct a Chunk

                // set up scratch space to store all the blocks
                blocks.clear();
                blocks.resize(curr.input_count() as usize, Default::default());

                let mode = curr.channel_count_mode();
                let count = curr.channel_count();
                let interpretation = curr.channel_interpretation();

                // all edges to this node are from its dependencies
                for edge in self.graph.edges_directed(ix, Direction::Incoming) {
                    let edge = edge.weight();
                    for connection in &edge.connections {
                        let mut block = connection
                            .cache
                            .borrow_mut()
                            .take()
                            .expect("Cache should have been filled from traversal");

                        match connection.input_idx {
                            PortIndex::Port(idx) => {
                                blocks[idx as usize].push(block);
                            },
                            PortIndex::Param(param) => {
                                // param inputs are downmixed to mono
                                // https://webaudio.github.io/web-audio-api/#dom-audionode-connect-destinationparam-output
                                block.mix(1, ChannelInterpretation::Speakers);
                                curr.get_param(param).add_block(block)
                            },
                            PortIndex::Listener(_) => curr.set_listenerdata(block),
                        }
                    }
                }

                for (i, mut blocks) in blocks.drain(..).enumerate() {
                    if blocks.is_empty() {
                        if curr.unconnected_input_is_empty() {
                            chunk.blocks[i] = Block::empty();
                        } else if mode == ChannelCountMode::Explicit {
                            // It's silence, but mix it anyway
                            chunk.blocks[i].mix(count, interpretation);
                        }
                    } else if blocks.len() == 1 {
                        chunk.blocks[i] = blocks.pop().expect("`blocks` had length 1");
                        match mode {
                            ChannelCountMode::Explicit => {
                                chunk.blocks[i].mix(count, interpretation);
                            },
                            ChannelCountMode::ClampedMax => {
                                if chunk.blocks[i].chan_count() > count {
                                    chunk.blocks[i].mix(count, interpretation);
                                }
                            },
                            // It's one channel, it maxes itself
                            ChannelCountMode::Max => (),
                        }
                    } else {
                        let mix_count = match mode {
                            ChannelCountMode::Explicit => count,
                            _ => {
                                let mut max = 0; // max channel count
                                for block in &blocks {
                                    max = cmp::max(max, block.chan_count());
                                }
                                if mode == ChannelCountMode::ClampedMax {
                                    max = cmp::min(max, count);
                                }
                                max
                            },
                        };
                        let block = blocks.into_iter().fold(Block::default(), |acc, mut block| {
                            block.mix(mix_count, interpretation);
                            acc.sum(block)
                        });
                        chunk.blocks[i] = block;
                    }
                }

                // actually run the node engine
                let mut out = curr.process(chunk, info);

                assert_eq!(out.len(), curr.output_count() as usize);
                if curr.output_count() == 0 {
                    continue;
                }

                // Count how many output connections fan out from each port
                // This is so that we don't have to needlessly clone audio buffers
                //
                // If this is inefficient, we can instead maintain this data
                // cached on the node
                output_counts.clear();
                output_counts.resize(curr.output_count() as usize, 0);
                for edge in self.graph.edges(ix) {
                    let edge = edge.weight();
                    for conn in &edge.connections {
                        if let PortIndex::Port(idx) = conn.output_idx {
                            output_counts[idx as usize] += 1;
                        } else {
                            unreachable!()
                        }
                    }
                }

                // all the edges from this node go to nodes which depend on it,
                // i.e. the nodes it outputs to. Store the blocks for retrieval.
                for edge in self.graph.edges(ix) {
                    let edge = edge.weight();
                    for conn in &edge.connections {
                        if let PortIndex::Port(idx) = conn.output_idx {
                            output_counts[idx as usize] -= 1;
                            // if there are no consumers left after this, take the data
                            let block = if output_counts[idx as usize] == 0 {
                                out[conn.output_idx].take()
                            } else {
                                out[conn.output_idx].clone()
                            };
                            *conn.cache.borrow_mut() = Some(block);
                        } else {
                            unreachable!()
                        }
                    }
                }
            }
        }
        // The destination node stores its output on itself, extract it.
        self.graph[self.dest_id.0]
            .node
            .borrow_mut()
            .destination_data()
            .expect("Destination node should have data cached")
    }

    /// Obtain a mutable reference to a node
    pub(crate) fn node_mut(&self, ix: NodeId) -> RefMut<'_, Box<dyn AudioNodeEngine>> {
        self.graph[ix.0].node.borrow_mut()
    }

    /// Detect cycles in this graph and return the indices of their nodes.
    ///
    /// This covers the cycle-related part of step 4.2. Tarjan's algorithm finds
    /// the cycles, and [`Self::process`] mutes the affected nodes as required by
    /// step 4.2.7.
    ///
    /// The outer render-loop steps, including returning `render_result`, are
    /// outside this method because [`Self::process`] returns audio data.
    ///
    /// <https://webaudio.github.io/web-audio-api/#rendering-loop>
    ///
    /// > 4. Process a render quantum.
    /// >    2. Order the AudioNodes of the BaseAudioContext to be processed.
    /// >       4. Let cycle breakers be an empty set of DelayNodes. It will contain all the
    /// >          DelayNodes that are part of a cycle.
    /// >       5. For each AudioNode node in nodes:
    /// >          1. If node is a DelayNode that is part of a cycle, add it to cycle breakers
    /// >             and remove it from nodes.
    /// >       6. For each DelayNode delay in cycle breakers:
    /// >          1. Let delayWriter and delayReader respectively be a DelayWriter and a
    /// >             DelayReader, for delay. Add delayWriter and delayReader to nodes. Disconnect
    /// >             delay from all its input and outputs.
    /// >             Note: This breaks the cycle: if a DelayNode is in a cycle, its two ends can be
    /// >             considered separately, because delay lines cannot be smaller than one render
    /// >             quantum when in a cycle.
    /// >       7. If nodes contains cycles, mute all the AudioNodes that are part of this cycle, and
    /// >          remove them from nodes.
    ///
    /// TODO: Implement steps 4.2.4–4.2.6 for cyclic `DelayNode`s by replacing
    /// each with a `DelayWriter` and `DelayReader`.
    fn detect_nodes_in_cycles(&self) -> FxHashSet<NodeIndex<DefaultIx>> {
        let mut cycle_nodes = FxHashSet::default();
        for component in tarjan_scc(&self.graph) {
            // Tarjan's algorithm groups the graph into strongly connected components.
            // A component with multiple nodes is a cycle; a single-node component is a
            // cycle only when the node has an edge to itself.
            let is_cycle = component.len() > 1 ||
                component.first().is_some_and(|node_index| {
                    self.graph
                        .edges(*node_index)
                        .any(|edge| edge.target() == *node_index)
                });
            if is_cycle {
                cycle_nodes.extend(component);
            }
        }
        cycle_nodes
    }

    /// <https://webaudio.github.io/web-audio-api/#available-for-reading>
    ///
    /// Making a buffer available for reading from an AudioNode means putting
    /// it in a state where other AudioNodes connected to this AudioNode can
    /// safely read from it.
    ///
    /// The specification does not require these buffers to be silent. This helper
    /// runs after [`AudioNodeEngine::mute_node`], so it fills the caches with
    /// silence for downstream nodes.
    fn fill_node_cache_with_silence(&self, node_index: NodeIndex<DefaultIx>, output_count: u32) {
        for edge in self.graph.edges(node_index) {
            let edge = edge.weight();
            for connection in &edge.connections {
                if let PortIndex::Port(index) = connection.output_idx {
                    if index < output_count {
                        *connection.cache.borrow_mut() = Some(Block::default());
                    }
                } else {
                    unreachable!()
                }
            }
        }
    }
}

impl Node {
    pub fn new(node: Box<dyn AudioNodeEngine>) -> Self {
        Node {
            node: RefCell::new(node),
        }
    }
}

impl Edge {
    pub fn new(input_idx: PortIndex<InputPort>, output_idx: PortIndex<OutputPort>) -> Self {
        Edge {
            connections: SmallVec::from_buf([Connection::new(input_idx, output_idx)]),
        }
    }
}

impl Connection {
    pub fn new(input_idx: PortIndex<InputPort>, output_idx: PortIndex<OutputPort>) -> Self {
        Connection {
            input_idx,
            output_idx,
            cache: RefCell::new(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Instant;

    use super::*;
    use crate::audio_node::{AudioNodeMessage, AudioScheduledSourceNodeMessage, ChannelInfo};
    use crate::biquad_filter_node::{BiquadFilterNode, BiquadFilterNodeOptions};
    use crate::block::{FRAMES_PER_BLOCK, Tick};
    use crate::buffer_source_node::{AudioBuffer, AudioBufferSourceNode, AudioBufferSourceNodeOptions};
    use crate::delay_node::{DelayNode, DelayNodeOptions};
    use crate::gain_node::{GainNode, GainNodeOptions};
    use crate::stereo_panner::{StereoPannerNode, StereoPannerOptions};

    fn info_at(block_idx: u64, sample_rate: f32) -> BlockInfo {
        let frame = Tick(block_idx * FRAMES_PER_BLOCK.0);
        BlockInfo {
            sample_rate,
            frame,
            time: frame.0 as f64 / sample_rate as f64,
        }
    }

    #[test]
    fn acyclic_graph_caches_topology_across_quanta() {
        let mut graph = AudioGraph::new(2);
        let ch = ChannelInfo::default();
        let buf = Arc::new(AudioBuffer::from_buffer(vec![0.5_f32; 1024], 44100.));
        let mut src = AudioBufferSourceNode::new(
            AudioBufferSourceNodeOptions {
                buffer: Some(buf),
                loop_enabled: true,
                ..Default::default()
            },
            ch,
        );
        src.message(
            AudioNodeMessage::AudioScheduledSourceNode(AudioScheduledSourceNodeMessage::Start(0.0)),
            44100.,
        );
        let src_id = graph.add_node(Box::new(src));
        let gain_id = graph.add_node(Box::new(GainNode::new(GainNodeOptions { gain: 0.5 }, ch)));
        graph.add_edge(src_id.output(0), gain_id.input(0));
        graph.add_edge(gain_id.output(0), graph.dest_id().input(0));

        assert!(graph.topology_dirty);
        let out0 = graph.process(&info_at(0, 44100.));
        assert!(!graph.topology_dirty);
        assert!(graph.cached_cycle_nodes.is_empty());
        assert!(!graph.cached_visit_order.is_empty());
        assert!((out0.blocks[0].data_chan(0)[0] - 0.25).abs() < 1e-6);

        let out1 = graph.process(&info_at(1, 44100.));
        assert!(!graph.topology_dirty);
        assert!((out1.blocks[0].data_chan(0)[0] - 0.25).abs() < 1e-6);
    }

    #[test]
    fn cycle_mutes_and_recovers_after_disconnect() {
        let mut graph = AudioGraph::new(2);
        let ch = ChannelInfo::default();
        let buf = Arc::new(AudioBuffer::from_buffer(vec![0.4_f32; 1024], 44100.));
        let mut src = AudioBufferSourceNode::new(
            AudioBufferSourceNodeOptions {
                buffer: Some(buf),
                loop_enabled: true,
                ..Default::default()
            },
            ch,
        );
        src.message(
            AudioNodeMessage::AudioScheduledSourceNode(AudioScheduledSourceNodeMessage::Start(0.0)),
            44100.,
        );
        let src_id = graph.add_node(Box::new(src));
        let g1 = graph.add_node(Box::new(GainNode::new(GainNodeOptions { gain: 1.0 }, ch)));
        let g2 = graph.add_node(Box::new(GainNode::new(GainNodeOptions { gain: 1.0 }, ch)));

        graph.add_edge(src_id.output(0), g1.input(0));
        graph.add_edge(g1.output(0), g2.input(0));
        graph.add_edge(g2.output(0), g1.input(0)); // cycle
        graph.add_edge(g1.output(0), graph.dest_id().input(0));

        let muted = graph.process(&info_at(0, 44100.));
        assert!(!graph.cached_cycle_nodes.is_empty());
        assert!(muted.blocks[0].is_silence() || muted.blocks[0].data_chan(0)[0] == 0.0);

        graph.disconnect_between(g2, g1);
        assert!(graph.topology_dirty);
        let recovered = graph.process(&info_at(1, 44100.));
        assert!(graph.cached_cycle_nodes.is_empty());
        assert!((recovered.blocks[0].data_chan(0)[0] - 0.4).abs() < 1e-6);
    }

    #[test]
    fn benchmark_minagi_like_65_node_graph_1000_quanta() {
        let mut graph = AudioGraph::new(2);
        let ch = ChannelInfo::default();
        let sample_rate = 44100.;
        let buf = Arc::new(AudioBuffer::from_buffers(
            vec![vec![0.02_f32; 4096], vec![-0.02_f32; 4096]],
            sample_rate,
        ));

        let master = graph.add_node(Box::new(GainNode::new(GainNodeOptions { gain: 0.8 }, ch)));
        let delay = graph.add_node(Box::new(DelayNode::new(
            DelayNodeOptions {
                max_delay_time: 1.0,
                delay_time: 0.05,
            },
            ch,
        )));
        graph.add_edge(master.output(0), delay.input(0));
        graph.add_edge(delay.output(0), graph.dest_id().input(0));
        graph.add_edge(master.output(0), graph.dest_id().input(0));

        // 13 looping sources -> Biquad -> StereoPanner -> Gain -> master, plus extra gains/filters
        for i in 0..13 {
            let mut src = AudioBufferSourceNode::new(
                AudioBufferSourceNodeOptions {
                    buffer: Some(Arc::clone(&buf)),
                    loop_enabled: true,
                    ..Default::default()
                },
                ch,
            );
            src.message(
                AudioNodeMessage::AudioScheduledSourceNode(
                    AudioScheduledSourceNodeMessage::Start(0.0),
                ),
                sample_rate,
            );
            let s_id = graph.add_node(Box::new(src));
            let f_id = graph.add_node(Box::new(BiquadFilterNode::new(
                BiquadFilterNodeOptions::default(),
                ch,
                sample_rate,
            )));
            let p_id = graph.add_node(Box::new(StereoPannerNode::new(
                StereoPannerOptions {
                    pan: ((i as f32) / 6.5) - 1.0,
                },
                ch,
            )));
            let g_id = graph.add_node(Box::new(GainNode::new(
                GainNodeOptions { gain: 0.5 },
                ch,
            )));
            graph.add_edge(s_id.output(0), f_id.input(0));
            graph.add_edge(f_id.output(0), p_id.input(0));
            graph.add_edge(p_id.output(0), g_id.input(0));
            graph.add_edge(g_id.output(0), master.input(0));
        }

        // Remaining nodes to match 65 nodes (20 gains, 15 filters, 14 panners, 15 sources, 1 delay)
        for _ in 0..2 {
            let f_id = graph.add_node(Box::new(BiquadFilterNode::new(
                BiquadFilterNodeOptions::default(),
                ch,
                sample_rate,
            )));
            graph.add_edge(f_id.output(0), master.input(0));
        }
        let extra_p = graph.add_node(Box::new(StereoPannerNode::new(
            StereoPannerOptions { pan: 0.0 },
            ch,
        )));
        graph.add_edge(extra_p.output(0), master.input(0));
        for _ in 0..6 {
            let g_id = graph.add_node(Box::new(GainNode::new(
                GainNodeOptions { gain: 0.1 },
                ch,
            )));
            graph.add_edge(g_id.output(0), master.input(0));
        }
        for _ in 0..2 {
            let s_id = graph.add_node(Box::new(AudioBufferSourceNode::new(
                AudioBufferSourceNodeOptions::default(),
                ch,
            )));
            graph.add_edge(s_id.output(0), master.input(0));
        }

        let start = Instant::now();
        let mut peak = 0.0_f32;
        for q in 0..1000 {
            let out = graph.process(&info_at(q, sample_rate));
            for ch_idx in 0..out.blocks[0].chan_count() {
                for &s in out.blocks[0].data_chan(ch_idx) {
                    peak = peak.max(s.abs());
                }
            }
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "minagi-like 65-node graph: 1000 quanta processed in {:.2} ms (peak={:.4})",
            elapsed_ms, peak
        );
        assert!(peak > 0.0);
    }
}
