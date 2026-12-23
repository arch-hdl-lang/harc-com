typedef logic signed [7:0] SignedByte;
module SvIntegerIndexed (
    input logic clk,
    input SignedByte [1:0] named_in,
    output SignedByte [1:0] named_out,
    input logic [127:0] wide_in,
    output logic [127:0] wide_out,
    input logic [64:0] edge_in,
    output logic [64:0] edge_out,
    input logic signed [127:0] signed_in,
    output logic signed [127:0] signed_out,
    input logic [3:0][7:0] packed_in,
    output logic [3:0][7:0] packed_out,
    input logic signed [1:0][7:0] signed_packed_in,
    output logic signed [1:0][7:0] signed_packed_out,
    input logic signed [7:0] array_in [0:3],
    output logic signed [7:0] array_out [0:3]
);
    assign named_out = named_in;
    assign wide_out = wide_in;
    assign edge_out = edge_in;
    assign signed_out = signed_in;
    assign packed_out = packed_in;
    assign signed_packed_out = signed_packed_in;
    assign array_out = array_in;
endmodule
